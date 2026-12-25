use std::collections::{BTreeSet, HashSet};

use domain::{DownloaderId, MediaId, SiteId, UserId};
use serde_json::{Value, json};
use store::{Db, DownloadOperationFilter, SiteMaintenanceReceiptFilter, Store};

use super::service::{map_store_call_error, run_app_read};
use super::types::{PluginServiceError, format_rfc3339};
use super::ui_queries::require_any_ui_cap;
use crate::http::store_wait::store_read;
use crate::management::ApiState;

pub(super) async fn run_db_read<T, F>(
    state: &ApiState,
    dbs: &'static [Db],
    work: F,
) -> Result<T, PluginServiceError>
where
    F: FnOnce(&Store) -> Result<T, store::StoreError> + Send + 'static,
    T: Send + 'static,
{
    Ok(store_read(state, dbs, work)
        .await
        .map_err(map_store_call_error)??)
}

fn site_supports_check_in(snapshot: &indexer::RegistrySnapshot, profile_id: &str) -> bool {
    if snapshot
        .profile(profile_id)
        .is_some_and(|profile| profile.supports_check_in())
    {
        return true;
    }
    let plugin_id = snapshot
        .indexer(profile_id)
        .and_then(|entry| entry.descriptor().source.plugin_id())
        .or_else(|| {
            indexer::parse_plugin_provider_id(profile_id)
                .ok()
                .map(|(pid, _)| pid)
        });
    plugin_id.is_some_and(|pid| {
        snapshot.maintenance_entries().any(|m| {
            let desc = m.descriptor();
            desc.source.plugin_id() == Some(pid)
                && desc.availability.is_enabled()
                && desc.actions.contains(&indexer::MaintenanceAction::CheckIn)
        })
    })
}

fn site_capabilities(supports_check_in: bool) -> Vec<&'static str> {
    if supports_check_in {
        vec!["search", "check-in"]
    } else {
        vec!["search"]
    }
}

fn encode_catalog_cursor(kind: &str, last_id: &str) -> String {
    use base64::Engine as _;
    let payload = json!({ "k": kind, "id": last_id }).to_string();
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload)
}

fn decode_catalog_cursor(cursor: &str, expected_kind: &str) -> Result<String, PluginServiceError> {
    use base64::Engine as _;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(cursor)
        .map_err(|_| {
            PluginServiceError::invalid("plugin.invalid_input", "invalid catalog cursor")
        })?;
    let val: Value = serde_json::from_slice(&bytes).map_err(|_| {
        PluginServiceError::invalid("plugin.invalid_input", "invalid catalog cursor")
    })?;
    let Some(obj) = val.as_object() else {
        return Err(PluginServiceError::invalid(
            "plugin.invalid_input",
            "invalid catalog cursor",
        ));
    };
    let kind = obj.get("k").and_then(Value::as_str).unwrap_or("");
    let id = obj.get("id").and_then(Value::as_str).unwrap_or("");
    if obj.len() != 2 || kind != expected_kind || id.is_empty() || id.chars().any(char::is_control)
    {
        return Err(PluginServiceError::invalid(
            "plugin.invalid_input",
            "invalid catalog cursor for requested kind",
        ));
    }
    Ok(id.to_owned())
}

fn catalog_page(
    kind: &str,
    mut rows: Vec<Value>,
    cursor: Option<&str>,
    limit: usize,
) -> Result<Value, PluginServiceError> {
    rows.sort_by(|a, b| {
        let aid = a.get("id").and_then(Value::as_str).unwrap_or("");
        let bid = b.get("id").and_then(Value::as_str).unwrap_or("");
        aid.cmp(bid)
    });
    let total = rows.len();
    let last_id = match cursor.map(str::trim).filter(|c| !c.is_empty()) {
        Some(raw) => Some(decode_catalog_cursor(raw, kind)?),
        None => None,
    };
    let mut page: Vec<Value> = rows
        .into_iter()
        .filter(|row| {
            let id = row.get("id").and_then(Value::as_str).unwrap_or("");
            last_id.as_deref().is_none_or(|last| id > last)
        })
        .take(limit + 1)
        .collect();
    let has_more = page.len() > limit;
    page.truncate(limit);
    let next_cursor = if has_more {
        page.last()
            .and_then(|row| row.get("id").and_then(Value::as_str))
            .map(|id| Value::String(encode_catalog_cursor(kind, id)))
            .unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    Ok(json!({ "items": page, "total": total, "next_cursor": next_cursor }))
}

pub(super) async fn query_config_options(
    state: &ApiState,
    caps: &BTreeSet<String>,
    kind: &str,
    cursor: Option<&str>,
    limit: usize,
) -> Result<Value, PluginServiceError> {
    let (cursor_kind, rows): (&str, Vec<Value>) = match kind {
        "sites" => {
            require_any_ui_cap(caps, &["read:sites"])?;
            let sites = run_app_read(state, move |store| Ok(store.list_sites()?)).await?;
            let snapshot = state.indexer.snapshot();
            (
                "config.options:sites",
                sites
                    .into_iter()
                    .map(|s| {
                        let supports_check_in = site_supports_check_in(&snapshot, &s.profile_id);
                        json!({
                            "id": s.id.to_string(),
                            "name": s.name,
                            "enabled": s.enabled,
                            "maintenance_via": s.maintenance_via.as_str(),
                            "supports_check_in": supports_check_in,
                            "capabilities": site_capabilities(supports_check_in),
                        })
                    })
                    .collect(),
            )
        }
        "downloaders" => {
            require_any_ui_cap(caps, &["read:downloaders", "read:downloads", "read:boost"])?;
            let rows = run_app_read(state, move |store| Ok(store.list_downloaders()?))
                .await?
                .into_iter()
                .map(|d| {
                    json!({
                        "id": d.id.to_string(),
                        "name": d.name,
                        "kind": d.kind.to_ascii_lowercase(),
                        "enabled": d.enabled,
                        "is_default": d.is_default,
                        "capabilities": [],
                    })
                })
                .collect();
            ("config.options:downloaders", rows)
        }
        "libraries" => {
            require_any_ui_cap(caps, &["read:libraries", "read:library", "read:catalog"])?;
            let rows = run_db_read(state, &[Db::Library], |store| {
                let mut visible = Vec::new();
                for l in store.list_libraries()? {
                    if store.library_accepts_work(&l.id)? {
                        visible.push(l);
                    }
                }
                Ok(visible)
            })
            .await?
            .into_iter()
            .map(|l| {
                json!({
                    "id": l.id,
                    "name": l.name,
                    "kind": format!("{:?}", l.kind).to_ascii_lowercase(),
                    "is_default": l.is_default,
                    "capabilities": [],
                })
            })
            .collect();
            ("config.options:libraries", rows)
        }
        "filters" => {
            require_any_ui_cap(caps, &["read:subscribes", "read:catalog"])?;
            let rows = run_app_read(state, move |store| Ok(store.list_filters()?))
                .await?
                .into_iter()
                .map(|f| {
                    json!({
                        "id": f.id.to_string(),
                        "name": f.name,
                        "capabilities": [],
                    })
                })
                .collect();
            ("config.options:filters", rows)
        }
        other => {
            return Err(PluginServiceError::invalid(
                "plugin.invalid_input",
                format!("unsupported config.options kind `{other}`"),
            ));
        }
    };
    catalog_page(cursor_kind, rows, cursor, limit)
}

pub(super) async fn query_sites_list(
    state: &ApiState,
    allowed_sites: Option<HashSet<SiteId>>,
    cursor: Option<&str>,
    limit: usize,
) -> Result<Value, PluginServiceError> {
    let sites = run_app_read(state, move |store| Ok(store.list_sites()?)).await?;
    let snapshot = state.indexer.snapshot();
    let rows: Vec<Value> = sites
        .into_iter()
        .filter(|s| allowed_sites.as_ref().is_none_or(|set| set.contains(&s.id)))
        .map(|s| {
            let supports_check_in = site_supports_check_in(&snapshot, &s.profile_id);
            json!({
                "id": s.id.to_string(),
                "name": s.name,
                "profile_id": s.profile_id,
                "enabled": s.enabled,
                "maintenance_via": s.maintenance_via.as_str(),
                "timezone": s.timezone,
                "rate_limit_per_minute": s.rate_limit_per_minute,
                "downloader_id": s.downloader_id.map(|d| d.to_string()),
                "has_cookie": s.cookie.as_deref().is_some_and(|c| !c.trim().is_empty()),
                "has_api_key": s.api_key.as_deref().is_some_and(|c| !c.trim().is_empty()),
                "supports_check_in": supports_check_in,
                "capabilities": site_capabilities(supports_check_in),
            })
        })
        .collect();
    catalog_page("sites.list", rows, cursor, limit)
}

pub(super) async fn query_downloaders_list(
    state: &ApiState,
    allowed_downloaders: Option<HashSet<DownloaderId>>,
    cursor: Option<&str>,
    limit: usize,
) -> Result<Value, PluginServiceError> {
    let rows = run_app_read(state, move |store| Ok(store.list_downloaders()?))
        .await?
        .into_iter()
        .filter(|d| {
            allowed_downloaders
                .as_ref()
                .is_none_or(|set| set.contains(&d.id))
        })
        .map(|d| {
            json!({
                "id": d.id.to_string(),
                "name": d.name,
                "kind": d.kind.to_ascii_lowercase(),
                "enabled": d.enabled,
                "is_default": d.is_default,
                "category": d.category,
            })
        })
        .collect();
    catalog_page("downloaders.list", rows, cursor, limit)
}

pub(super) async fn query_libraries_list(
    state: &ApiState,
    allowed_libraries: Option<HashSet<String>>,
    cursor: Option<&str>,
    limit: usize,
) -> Result<Value, PluginServiceError> {
    let rows = run_db_read(state, &[Db::Library], move |store| {
        let mut visible = Vec::new();
        for l in store.list_libraries()? {
            if allowed_libraries
                .as_ref()
                .is_none_or(|set| set.contains(&l.id))
                && store.library_accepts_work(&l.id)?
            {
                visible.push(l);
            }
        }
        Ok(visible)
    })
    .await?
    .into_iter()
    .map(|l| {
        json!({
            "id": l.id,
            "name": l.name,
            "kind": format!("{:?}", l.kind).to_ascii_lowercase(),
            "is_default": l.is_default,
        })
    })
    .collect();
    catalog_page("libraries.list", rows, cursor, limit)
}

pub(super) async fn query_filters_list(
    state: &ApiState,
    cursor: Option<&str>,
    limit: usize,
) -> Result<Value, PluginServiceError> {
    let rows = run_app_read(state, move |store| Ok(store.list_filters()?))
        .await?
        .into_iter()
        .map(|f| {
            json!({
                "id": f.id.to_string(),
                "name": f.name,
                "atom_count": f.atoms.len(),
                "keep_old_versions": f.keep_old_versions,
            })
        })
        .collect();
    catalog_page("filters.list", rows, cursor, limit)
}

pub(super) async fn query_subscribes_list(
    state: &ApiState,
    user_id: UserId,
    media_id: Option<MediaId>,
    allowed_subscribes: Option<HashSet<String>>,
    cursor: Option<String>,
    limit: usize,
) -> Result<Value, PluginServiceError> {
    let mut subs = run_db_read(state, &[Db::Subscribe], move |store| {
        store.list_subscribes_for_user_with_revisions(user_id)
    })
    .await?;
    if let Some(allowed) = allowed_subscribes.as_ref() {
        subs.retain(|(s, _)| allowed.contains(&s.id.to_string()));
    }
    if let Some(mid) = media_id {
        subs.retain(|(s, _)| s.media_id == mid);
    }
    subs.sort_by_key(|(s, _)| s.id.to_string());
    let total = subs.len();
    let cursor_str = cursor.as_deref().map(str::trim).filter(|c| !c.is_empty());
    let filtered: Vec<_> = subs
        .into_iter()
        .filter(|(s, _)| cursor_str.is_none_or(|c| s.id.to_string().as_str() > c))
        .collect();
    let has_more = filtered.len() > limit;
    let page_items: Vec<_> = filtered.into_iter().take(limit).collect();
    let next_cursor = if has_more {
        page_items
            .last()
            .map(|(s, _)| Value::String(s.id.to_string()))
    } else {
        None
    };
    let items: Vec<Value> = page_items
        .into_iter()
        .map(|(s, policy_revision)| {
            json!({
                "id": s.id.to_string(),
                "media_id": s.media_id.to_string(),
                "tracking_state": s.tracking_state,
                "search_interval_secs": s.search_interval_secs,
                "revision": policy_revision.to_string(),
            })
        })
        .collect();
    Ok(json!({ "items": items, "total": total, "next_cursor": next_cursor }))
}

pub(super) async fn query_media_get(
    state: &ApiState,
    media_id: MediaId,
    allowed_libraries: Option<HashSet<String>>,
    require_library_match: bool,
) -> Result<Value, PluginServiceError> {
    let (media, library_id) = run_db_read(state, &[Db::Library], move |store| {
        let Some(media) = store.get_media(media_id)? else {
            return Ok((None, None));
        };
        let coverages = store.file_coverage_for_media(media_id)?;
        let mut visible_cache = std::collections::HashMap::<String, bool>::new();
        let mut allowed_covs = Vec::new();
        for fc in &coverages {
            let lib_key = fc.file.library_id.to_string();
            if !allowed_libraries
                .as_ref()
                .is_none_or(|set| set.contains(&lib_key))
            {
                continue;
            }
            let accepts = match visible_cache.get(&lib_key) {
                Some(&ok) => ok,
                None => {
                    let ok = store.library_accepts_work(&lib_key)?;
                    visible_cache.insert(lib_key.clone(), ok);
                    ok
                }
            };
            if accepts {
                allowed_covs.push(fc);
            }
        }
        let lib_id = allowed_covs
            .iter()
            .find(|fc| fc.file.publication == domain::FilePublication::Published)
            .or_else(|| allowed_covs.first())
            .map(|fc| fc.file.library_id.to_string());
        Ok((Some(media), lib_id))
    })
    .await?;
    let media =
        media.ok_or_else(|| PluginServiceError::not_found("media.missing", "media not found"))?;
    if require_library_match && library_id.is_none() {
        return Err(super::read_scope::denied_err(
            "read grant does not cover target media library",
        ));
    }
    Ok(json!({
        "id": media.id.to_string(),
        "title": media.title,
        "kind": format!("{:?}", media.kind).to_ascii_lowercase(),
        "year": media.year,
        "tmdb_id": media.tmdb_id,
        "douban_id": media.douban_id,
        "library_id": library_id,
        "revision": "1",
    }))
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn query_downloads_list(
    state: &ApiState,
    plugin_id: &str,
    site_id: Option<SiteId>,
    downloader_id: Option<DownloaderId>,
    general_scope: Option<store::download_operations::DownloadRowScope>,
    boost_scope: Option<store::download_operations::DownloadRowScope>,
    limit: usize,
    cursor: Option<String>,
) -> Result<Value, PluginServiceError> {
    let pid = plugin_id.to_string();
    let (page, owned_map) = run_db_read(state, &[Db::Subscribe], move |store| {
        let boost_arg = boost_scope.as_ref().map(|s| (pid.as_str(), s));
        let page = store.list_download_operations_scoped(
            &DownloadOperationFilter {
                site_id,
                downloader_id,
                ..DownloadOperationFilter::default()
            },
            general_scope.as_ref(),
            boost_arg,
            cursor.as_deref(),
            Some(limit),
        )?;
        let op_ids: Vec<String> = page
            .items
            .iter()
            .filter(|op| op.plugin_id.as_deref() == Some(pid.as_str()))
            .map(|op| op.operation_id.clone())
            .collect();
        let owned_map = store.owned_download_targets_for_operations(&pid, &op_ids)?;
        Ok((page, owned_map))
    })
    .await?;
    let items: Vec<Value> = page
        .items
        .into_iter()
        .map(|op| {
            let owned_task = owned_map.get(&op.operation_id).map(|target| {
                json!({
                    "id": target.display_id(),
                    "revision": target.expected_revision().to_string(),
                })
            });
            json!({
                "id": op.operation_id,
                "downloader_id": op.downloader_id.map(|d| d.to_string()),
                "site_id": op.site_id.filter(|s| !s.as_uuid().is_nil()).map(|s| s.to_string()),
                "revision": op.revision.to_string(),
                "info_hash": op.info_hash,
                "state": op.state.as_str(),
                "verified_bytes": op.verified_bytes,
                "updated_at": format_rfc3339(op.updated_at),
                "owned_task": owned_task,
            })
        })
        .collect();
    Ok(json!({ "items": items, "next_cursor": page.next_cursor }))
}

pub(super) async fn query_checkin_receipts(
    state: &ApiState,
    site_id: Option<SiteId>,
    allowed_sites: Option<HashSet<SiteId>>,
    cursor: Option<String>,
    limit: usize,
) -> Result<Value, PluginServiceError> {
    let page = run_app_read(state, move |store| {
        Ok(store.list_site_maintenance_receipts_scoped(
            &SiteMaintenanceReceiptFilter {
                site_id,
                action: Some(store::SiteMaintenanceAction::CheckIn),
                state: None,
            },
            allowed_sites.as_ref(),
            cursor.as_deref(),
            Some(limit),
        )?)
    })
    .await?;
    let items: Vec<Value> = page
        .items
        .into_iter()
        .map(|r| {
            json!({
                "receipt_id": r.receipt_id.to_string(),
                "site_id": r.site_id.to_string(),
                "action": r.action.as_str(),
                "state": r.state.as_str(),
                "provider_id": r.provider_id,
                "outcome": r.outcome,
                "evidence": r.evidence,
                "updated_at": format_rfc3339(r.updated_at),
            })
        })
        .collect();
    Ok(json!({ "items": items, "next_cursor": page.next_cursor }))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::sync::Arc;

    use domain::{MaintenanceVia, Site, SiteId};
    use serde_json::json;

    use super::*;

    fn mk_site(name: &str, profile_id: &str) -> Site {
        Site {
            id: SiteId::new(),
            name: name.into(),
            url: format!("https://{profile_id}.example"),
            profile_id: profile_id.into(),
            cookie: Some("uid=1".into()),
            api_key: None,
            rss_url: None,
            proxy: None,
            rate_limit_per_minute: None,
            cdp_url: None,
            downloader_id: None,
            enabled: true,
            maintenance_via: MaintenanceVia::Http,
            browser_search: false,
            timezone: "UTC".into(),
        }
    }

    #[tokio::test]
    async fn site_ui_queries_compute_supports_check_in_and_gate_check_in_capability() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let store = Arc::new(Store::open(dir.path().join("data")).unwrap());
        let dl = Arc::new(downloader::MemoryDownloader::new(dir.path().join("dl")));
        let snap = indexer::RegistrySnapshot::builtin().unwrap();
        let fetcher = Arc::new(crate::http_fetcher::HttpFetcher::new());
        let state =
            crate::ApiState::new_arc(store.clone(), "ui-q-test".into(), snap, fetcher, dl).unwrap();

        let pter = mk_site("Pter", "pterclub");
        let hdarea = mk_site("HDArea", "hdarea");
        let mteam = mk_site("MTeam", "mteam");
        let audiences = mk_site("Audiences", "audiences");
        for s in [&pter, &hdarea, &mteam, &audiences] {
            store.insert_site(s).unwrap();
        }

        let caps: BTreeSet<String> = ["read:sites".to_string()].into_iter().collect();
        let opts = query_config_options(&state, &caps, "sites", None, 20)
            .await
            .unwrap();
        let list = query_sites_list(&state, None, None, 20).await.unwrap();

        for resp in [&opts, &list] {
            let items = resp["items"].as_array().unwrap();
            for (site, expected_ci) in [
                (&pter, true),
                (&hdarea, true),
                (&mteam, false),
                (&audiences, false),
            ] {
                let row = items
                    .iter()
                    .find(|i| i["id"] == site.id.to_string())
                    .unwrap();
                assert_eq!(row["supports_check_in"], json!(expected_ci), "{row}");
                let expected_caps = if expected_ci {
                    json!(["search", "check-in"])
                } else {
                    json!(["search"])
                };
                assert_eq!(row["capabilities"], expected_caps, "{row}");
            }
        }
    }
}
