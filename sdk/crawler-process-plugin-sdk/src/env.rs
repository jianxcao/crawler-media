//! Runtime environment parsing for `CM_PLUGIN_*` and standalone `--listen` fallback.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibraryRootEntry {
    pub root_id: String,
    pub path: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibraryRoots {
    pub library_id: String,
    pub name: String,
    pub roots: Vec<LibraryRootEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ListenTarget {
    Unix(PathBuf),
    Tcp(SocketAddr),
}

#[derive(Clone, Debug)]
pub struct PluginRuntimeEnv {
    pub plugin_id: String,
    pub version: String,
    pub generation: u64,
    pub listen: ListenTarget,
    pub data_dir: PathBuf,
    pub library_roots: Vec<LibraryRoots>,
    pub writable_dirs: BTreeMap<String, Vec<PathBuf>>,
}

#[derive(Debug, thiserror::Error)]
pub enum SdkEnvError {
    #[error("missing required environment variable or flag: {0}")]
    Missing(String),
    #[error("invalid value for {name}: {reason}")]
    Invalid { name: &'static str, reason: String },
}

impl PluginRuntimeEnv {
    /// Load plugin configuration from process environment variables and CLI args.
    ///
    /// - When `CM_PLUGIN_SOCK` is set, listens on that Unix Domain Socket.
    /// - Otherwise checks `--listen <host:port>` (or `CM_PLUGIN_LISTEN`) so the
    ///   plugin binary can run completely standalone for local dev or debugging.
    pub fn from_env_and_args() -> Result<Self, SdkEnvError> {
        let args: Vec<String> = std::env::args().skip(1).collect();
        let vars: BTreeMap<String, String> = std::env::vars().collect();
        Self::parse(&vars, &args)
    }

    pub fn parse(vars: &BTreeMap<String, String>, args: &[String]) -> Result<Self, SdkEnvError> {
        let listen = parse_listen_target(vars, args)?;
        let plugin_id = vars
            .get("CM_PLUGIN_ID")
            .filter(|s| !s.trim().is_empty())
            .cloned()
            .unwrap_or_else(|| "standalone".to_string());
        let version = vars
            .get("CM_PLUGIN_VERSION")
            .filter(|s| !s.trim().is_empty())
            .cloned()
            .unwrap_or_else(|| "0.0.0".to_string());
        let generation = match vars.get("CM_PLUGIN_GENERATION") {
            Some(raw) => raw.parse::<u64>().map_err(|e| SdkEnvError::Invalid {
                name: "CM_PLUGIN_GENERATION",
                reason: e.to_string(),
            })?,
            None => 0,
        };
        let data_dir = vars
            .get("CM_PLUGIN_DATA_DIR")
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("./data"));
        let library_roots = match vars
            .get("CM_LIBRARY_ROOTS_JSON")
            .filter(|s| !s.trim().is_empty())
        {
            Some(raw) => serde_json::from_str(raw).map_err(|e| SdkEnvError::Invalid {
                name: "CM_LIBRARY_ROOTS_JSON",
                reason: e.to_string(),
            })?,
            None => Vec::new(),
        };
        let writable_dirs = match vars
            .get("CM_WRITABLE_DIRS_JSON")
            .filter(|s| !s.trim().is_empty())
        {
            Some(raw) => serde_json::from_str(raw).map_err(|e| SdkEnvError::Invalid {
                name: "CM_WRITABLE_DIRS_JSON",
                reason: e.to_string(),
            })?,
            None => BTreeMap::new(),
        };
        Ok(Self {
            plugin_id,
            version,
            generation,
            listen,
            data_dir,
            library_roots,
            writable_dirs,
        })
    }
}

fn parse_listen_target(
    vars: &BTreeMap<String, String>,
    args: &[String],
) -> Result<ListenTarget, SdkEnvError> {
    if let Some(sock) = vars.get("CM_PLUGIN_SOCK").filter(|s| !s.trim().is_empty()) {
        return Ok(ListenTarget::Unix(PathBuf::from(sock)));
    }
    let cli_listen = parse_flag(args, "--listen");
    let raw_tcp = cli_listen.or_else(|| {
        vars.get("CM_PLUGIN_LISTEN")
            .filter(|s| !s.trim().is_empty())
            .map(String::as_str)
    });
    let Some(raw) = raw_tcp else {
        return Err(SdkEnvError::Missing(
            "CM_PLUGIN_SOCK (or --listen <addr> for standalone mode)".into(),
        ));
    };
    let addr = raw
        .parse::<SocketAddr>()
        .map_err(|e| SdkEnvError::Invalid {
            name: "listen",
            reason: e.to_string(),
        })?;
    Ok(ListenTarget::Tcp(addr))
}

fn parse_flag<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == flag {
            return iter.next().map(String::as_str);
        }
        if let Some(val) = arg.strip_prefix(flag).and_then(|s| s.strip_prefix('=')) {
            return Some(val);
        }
    }
    None
}
