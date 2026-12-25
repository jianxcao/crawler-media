use std::collections::HashSet;

use domain::{DownloaderId, SiteId};
use store::plugins::{PluginGrant, PluginGrantScope};

use super::ports::{
    parse_downloader_scope_id, parse_library_scope_id, parse_site_scope_id,
    parse_subscribe_scope_id,
};
use super::types::PluginServiceError;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum EffectiveReadScope {
    Denied,
    Global,
    Scoped {
        sites: HashSet<SiteId>,
        downloaders: HashSet<DownloaderId>,
        objects: HashSet<(String, String)>,
    },
}

impl EffectiveReadScope {
    pub(crate) fn is_denied(&self) -> bool {
        matches!(self, Self::Denied)
    }

    pub(crate) fn allowed_filters(
        &self,
        req_sites: &[SiteId],
        req_dls: &[DownloaderId],
    ) -> Result<(Option<&HashSet<SiteId>>, Option<&HashSet<DownloaderId>>), &'static str> {
        match self {
            Self::Denied => Err("missing required read grant"),
            Self::Global => Ok((None, None)),
            Self::Scoped {
                sites, downloaders, ..
            } => {
                if sites.is_empty() && downloaders.is_empty() {
                    return Err("read grant covers no site or downloader scope");
                }
                if !sites.is_empty() && req_sites.iter().any(|s| !sites.contains(s)) {
                    return Err("read grant does not cover requested site");
                }
                if !downloaders.is_empty() && req_dls.iter().any(|d| !downloaders.contains(d)) {
                    return Err("read grant does not cover requested downloader");
                }
                if sites.is_empty() && !req_sites.is_empty() {
                    return Err("read grant is downloader-scoped only");
                }
                Ok((
                    (!sites.is_empty()).then_some(sites),
                    (!downloaders.is_empty()).then_some(downloaders),
                ))
            }
        }
    }

    pub(crate) fn to_download_row_scope(
        &self,
        req_sites: &[SiteId],
        req_dls: &[DownloaderId],
    ) -> Result<store::download_operations::DownloadRowScope, &'static str> {
        let (sites, dls) = self.allowed_filters(req_sites, req_dls)?;
        Ok(store::download_operations::DownloadRowScope {
            allowed_sites: sites.cloned(),
            allowed_downloaders: dls.cloned(),
        })
    }

    pub(crate) fn covers_site(&self, site_id: SiteId) -> bool {
        match self {
            Self::Denied => false,
            Self::Global => true,
            Self::Scoped { sites, .. } => sites.contains(&site_id),
        }
    }

    pub(crate) fn covers_downloader(&self, dl_id: DownloaderId) -> bool {
        match self {
            Self::Denied => false,
            Self::Global => true,
            Self::Scoped { downloaders, .. } => downloaders.contains(&dl_id),
        }
    }

    pub(crate) fn covers_download_target(
        &self,
        site_id: Option<SiteId>,
        dl_id: DownloaderId,
    ) -> bool {
        match self {
            Self::Denied => false,
            Self::Global => true,
            Self::Scoped {
                sites, downloaders, ..
            } => {
                if sites.is_empty() && downloaders.is_empty() {
                    return false;
                }
                let site_ok = sites.is_empty() || site_id.is_some_and(|s| sites.contains(&s));
                let dl_ok = downloaders.is_empty() || downloaders.contains(&dl_id);
                site_ok && dl_ok
            }
        }
    }

    pub(crate) fn covers_object(&self, kind: &str, id: &str) -> bool {
        match self {
            Self::Denied => false,
            Self::Global => true,
            Self::Scoped { objects, .. } => {
                let k = kind.trim().to_ascii_lowercase();
                let norm = match k.as_str() {
                    "library" => match parse_library_scope_id(id) {
                        Some(lid) => lid.to_string(),
                        None => return false,
                    },
                    "subscribe" => match parse_subscribe_scope_id(id) {
                        Some(sid) => sid.to_string(),
                        None => return false,
                    },
                    _ => uuid::Uuid::parse_str(id.trim())
                        .map_or_else(|_| id.trim().to_ascii_lowercase(), |u| u.to_string()),
                };
                objects.contains(&(k, norm))
            }
        }
    }

    pub(crate) fn allowed_site_set(&self) -> Result<Option<&HashSet<SiteId>>, &'static str> {
        match self {
            Self::Denied => Err("missing required read grant"),
            Self::Global => Ok(None),
            Self::Scoped { sites, .. } if !sites.is_empty() => Ok(Some(sites)),
            Self::Scoped { .. } => Err("read grant covers no valid site scope"),
        }
    }

    pub(crate) fn allowed_downloader_set(
        &self,
    ) -> Result<Option<&HashSet<DownloaderId>>, &'static str> {
        match self {
            Self::Denied => Err("missing required read grant"),
            Self::Global => Ok(None),
            Self::Scoped { downloaders, .. } if !downloaders.is_empty() => Ok(Some(downloaders)),
            Self::Scoped { .. } => Err("read grant covers no valid downloader scope"),
        }
    }

    fn allowed_object_set(
        &self,
        expected_kind: &str,
        err_msg: &'static str,
    ) -> Result<Option<HashSet<String>>, &'static str> {
        match self {
            Self::Denied => Err("missing required read grant"),
            Self::Global => Ok(None),
            Self::Scoped { objects, .. } => {
                let ids: HashSet<String> = objects
                    .iter()
                    .filter(|(k, _)| k == expected_kind)
                    .map(|(_, id)| id.clone())
                    .collect();
                if ids.is_empty() {
                    Err(err_msg)
                } else {
                    Ok(Some(ids))
                }
            }
        }
    }

    pub(crate) fn allowed_library_set(&self) -> Result<Option<HashSet<String>>, &'static str> {
        self.allowed_object_set("library", "read grant covers no valid library scope")
    }

    pub(crate) fn allowed_subscribe_set(&self) -> Result<Option<HashSet<String>>, &'static str> {
        self.allowed_object_set("subscribe", "read grant covers no valid subscribe scope")
    }
}

/// Evaluate strict `read:boost` grant scope (used by both runtime ports and UI queries).
/// Rejects invalid/unsupported scopes and narrows global/site grants to `bound_site`.
pub(crate) fn evaluate_boost_read_scope(
    grants: &[PluginGrant],
    bound_site: Option<SiteId>,
) -> Result<EffectiveReadScope, &'static str> {
    let mut global = false;
    let mut sites = HashSet::new();
    let mut downloaders = HashSet::new();
    for g in grants.iter().filter(|g| g.capability == "read:boost") {
        match &g.scope {
            PluginGrantScope::Global => global = true,
            PluginGrantScope::Site(sid) => {
                sites.insert(*sid);
            }
            PluginGrantScope::Object { kind, id } => match kind.trim() {
                "pool" => global = true,
                "site" => {
                    let sid = parse_site_scope_id(id).ok_or("invalid read:boost site scope")?;
                    sites.insert(sid);
                }
                "downloader" => {
                    let dl = parse_downloader_scope_id(id)
                        .ok_or("invalid read:boost downloader scope")?;
                    downloaders.insert(dl);
                }
                _ => return Err("unsupported read:boost scope kind"),
            },
        }
    }
    if let Some(bs) = bound_site {
        if global {
            sites.clear();
            sites.insert(bs);
            downloaders.clear();
            global = false;
        } else if !sites.is_empty() {
            sites.retain(|s| *s == bs);
            if sites.is_empty() {
                return Err("read:boost grant does not cover bound site");
            }
        } else if !downloaders.is_empty() {
            sites.insert(bs);
        }
    }
    if global {
        return Ok(EffectiveReadScope::Global);
    }
    if sites.is_empty() && downloaders.is_empty() {
        return Err("read:boost grant covers no valid scope");
    }
    Ok(EffectiveReadScope::Scoped {
        sites,
        downloaders,
        objects: HashSet::new(),
    })
}

/// Evaluate effective read scope across a set of acceptable UI capabilities.
/// Rejects (returns `Denied`) if no valid scope exists.
pub(crate) fn evaluate_ui_read_scope(
    grants: &[PluginGrant],
    required_caps: &[&str],
) -> EffectiveReadScope {
    let mut global = false;
    let mut sites = HashSet::new();
    let mut downloaders = HashSet::new();
    let mut objects = HashSet::new();
    for g in grants
        .iter()
        .filter(|g| required_caps.contains(&g.capability.as_str()))
    {
        match &g.scope {
            PluginGrantScope::Global => global = true,
            PluginGrantScope::Site(sid) => {
                sites.insert(*sid);
            }
            PluginGrantScope::Object { kind, id } => {
                let k = kind.trim().to_ascii_lowercase();
                match k.as_str() {
                    "pool" => {}
                    "site" => {
                        if let Some(sid) = parse_site_scope_id(id) {
                            sites.insert(sid);
                        }
                    }
                    "downloader" => {
                        if let Some(dl) = parse_downloader_scope_id(id) {
                            downloaders.insert(dl);
                        }
                    }
                    "library" => {
                        if let Some(lid) = parse_library_scope_id(id) {
                            objects.insert((k, lid.to_string()));
                        }
                    }
                    "subscribe" => {
                        if let Some(sid) = parse_subscribe_scope_id(id) {
                            objects.insert((k, sid.to_string()));
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    if global {
        EffectiveReadScope::Global
    } else if sites.is_empty() && downloaders.is_empty() && objects.is_empty() {
        EffectiveReadScope::Denied
    } else {
        EffectiveReadScope::Scoped {
            sites,
            downloaders,
            objects,
        }
    }
}

pub(crate) fn denied_err(msg: impl Into<String>) -> PluginServiceError {
    PluginServiceError::forbidden("plugin.capability_denied", msg)
}
