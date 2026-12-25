use std::collections::HashMap;
use std::time::Duration;

use domain::{Site, SiteId, Torrent, UserId};
use serde::Deserialize;
use serde_json::{Value, json};
use store::plugins::{
    PluginIndexerSearchCache, PluginIndexerSearchSiteBinding, PluginRecord, PluginSubject,
    plugin_indexer_search_payload_json,
};
use uuid::Uuid;

use super::effect::{ExternalEffectStep, PluginEffectContext};
use super::service::run_app_read;
use super::types::PluginServiceError;
use crate::management::ApiState;

pub(super) fn stale_site() -> PluginServiceError {
    PluginServiceError::conflict(
        "plugin.stale_handle",
        "site has changed; resolve the site handle again",
    )
}

async fn load_cached_search(
    state: &ApiState,
    plugin: &PluginRecord,
    actor_user_id: UserId,
    op_id: Uuid,
) -> Result<Value, PluginServiceError> {
    let pid = plugin.plugin_id.clone();
    let generation = plugin.generation;
    let cache = run_app_read(state, move |store| {
        Ok(store.get_plugin_indexer_search_cache(
            &PluginSubject::User(actor_user_id),
            &pid,
            generation,
            op_id,
        )?)
    })
    .await?;
    match cache {
        PluginIndexerSearchCache::Ready(result) => Ok(result),
        PluginIndexerSearchCache::Missing => Err(PluginServiceError::not_found(
            "plugin.operation_missing",
            "search operation not found",
        )),
        PluginIndexerSearchCache::WrongSubject => Err(PluginServiceError::forbidden(
            "plugin.forbidden",
            "search operation belongs to a different subject",
        )),
        PluginIndexerSearchCache::StaleGeneration => Err(PluginServiceError::conflict(
            "plugin.stale_generation",
            "search operation belongs to an earlier plugin generation",
        )),
        PluginIndexerSearchCache::NotReady => Err(PluginServiceError::conflict(
            "plugin.operation_not_ready",
            "search operation has not finished",
        )),
        PluginIndexerSearchCache::Unsuccessful => Err(PluginServiceError::conflict(
            "plugin.operation_unsuccessful",
            "search did not complete successfully",
        )),
        PluginIndexerSearchCache::SiteReadDenied => Err(PluginServiceError::forbidden(
            "plugin.capability_denied",
            "current read:sites grant does not cover all cached search sites",
        )),
        PluginIndexerSearchCache::StaleSite => Err(stale_site()),
    }
}

fn cached_items(result: &Value) -> &[Value] {
    result
        .get("items")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
}

pub(crate) async fn validate_cached_torrent_handle(
    state: &ApiState,
    plugin: &PluginRecord,
    actor_user_id: UserId,
    entity_id: &str,
) -> Result<(), PluginServiceError> {
    let (op_id, index) = entity_id
        .split_once(':')
        .and_then(|(id, index)| Some((id.parse::<Uuid>().ok()?, index.parse::<usize>().ok()?)))
        .ok_or_else(|| {
            PluginServiceError::invalid(
                "plugin.invalid_handle",
                "invalid cached candidate handle target",
            )
        })?;
    let result = load_cached_search(state, plugin, actor_user_id, op_id).await?;
    if cached_items(&result).get(index).is_none() {
        return Err(PluginServiceError::invalid(
            "plugin.invalid_handle",
            "invalid cached candidate position",
        ));
    }
    Ok(())
}

pub(crate) async fn query_indexer_cached(
    state: &ApiState,
    plugin: &PluginRecord,
    actor_user_id: UserId,
    op_id: Uuid,
    cursor: Option<&str>,
    limit: usize,
) -> Result<Value, PluginServiceError> {
    let result = load_cached_search(state, plugin, actor_user_id, op_id).await?;
    let fallback_site_id = result
        .get("site_id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let raw_items = cached_items(&result);

    let offset = cached_offset(op_id, cursor, raw_items.len())?;
    let uid = actor_user_id.to_string();
    let mut sanitized = Vec::with_capacity((raw_items.len() - offset).min(limit));
    // Handle identity is the absolute position in this immutable operation result.
    for (idx, item) in raw_items.iter().enumerate().skip(offset).take(limit) {
        let entity_id = format!("{op_id}:{idx}");
        let (handle, _) = state.plugins.ui_handles().mint(
            &plugin.plugin_id,
            plugin.generation,
            &uid,
            "torrent",
            &entity_id,
            1,
        )?;
        sanitized.push(sanitize_cached_torrent(item, fallback_site_id, handle));
    }

    let end = offset + sanitized.len();
    let next_cursor = (end < raw_items.len()).then(|| format!("{op_id}:{end}"));
    Ok(json!({
        "search_operation_id": op_id,
        "state": "succeeded",
        "items": sanitized,
        "next_cursor": next_cursor,
    }))
}

fn cached_offset(
    op_id: Uuid,
    cursor: Option<&str>,
    total: usize,
) -> Result<usize, PluginServiceError> {
    let Some(cursor) = cursor else {
        return Ok(0);
    };
    cursor
        .strip_prefix(&format!("{op_id}:"))
        .filter(|raw| !raw.starts_with('0') && raw.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|raw| raw.parse::<usize>().ok())
        .filter(|offset| (1..total).contains(offset))
        .ok_or_else(|| {
            PluginServiceError::invalid("plugin.invalid_input", "invalid indexer cache cursor")
        })
}

fn sanitize_cached_torrent(item: &Value, fallback_site_id: &str, handle: String) -> Value {
    let site_id = item
        .get("site_id")
        .and_then(Value::as_str)
        .unwrap_or(fallback_site_id);
    let title = item.get("title").and_then(Value::as_str).unwrap_or("");
    let size = item
        .get("size")
        .or_else(|| item.get("size_bytes"))
        .and_then(Value::as_u64);
    let seeders = item.get("seeders").and_then(Value::as_u64);
    let leechers = item.get("leechers").and_then(Value::as_u64);
    let published_at = item
        .get("published_at")
        .or_else(|| item.get("upload_time"))
        .and_then(Value::as_str);
    let free = item.get("free").and_then(Value::as_bool);
    let hr = item.get("hr").and_then(Value::as_bool);
    let category = item.get("category").and_then(Value::as_str);
    let mut labels: Vec<String> = item
        .get("labels")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    if labels.is_empty() {
        if free == Some(true) {
            labels.push("free".into());
        }
        if hr == Some(true) {
            labels.push("hr".into());
        }
        if let Some(cat) = category.filter(|c| !c.trim().is_empty()) {
            labels.push(cat.to_string());
        }
    }
    json!({
        "handle": handle,
        "site_id": site_id,
        "title": title,
        "size": size,
        "size_bytes": size,
        "seeders": seeders,
        "leechers": leechers,
        "published_at": published_at,
        "free": free,
        "hr": hr,
        "category": category,
        "labels": labels,
    })
}

#[derive(Deserialize)]
struct IndexerSearchPayload {
    #[serde(default)]
    site_ids: Option<Vec<SiteId>>,
    #[serde(default)]
    site_id: Option<SiteId>,
    #[serde(default)]
    site_bindings: Vec<PluginIndexerSearchSiteBinding>,
    #[serde(default)]
    keyword: Option<String>,
    #[serde(default)]
    query: Option<String>,
    #[serde(default)]
    page: Option<u32>,
}

impl IndexerSearchPayload {
    fn search_term(&self) -> Option<&str> {
        self.keyword
            .as_deref()
            .or(self.query.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    fn site_ids(&self) -> &[SiteId] {
        self.site_ids
            .as_deref()
            .filter(|ids| !ids.is_empty())
            .unwrap_or(self.site_id.as_slice())
    }

    fn bindings_cover_payload(&self) -> bool {
        !self.site_bindings.is_empty()
            && self
                .site_ids()
                .iter()
                .copied()
                .eq(self.site_bindings.iter().map(|b| b.site_id))
    }
}

pub(super) fn search_site_bindings(
    payload: &Value,
) -> Result<Vec<PluginIndexerSearchSiteBinding>, PluginServiceError> {
    let req: IndexerSearchPayload = serde_json::from_value(payload.clone())
        .map_err(|e| PluginServiceError::invalid("plugin.invalid_input", e.to_string()))?;
    if !req.bindings_cover_payload() {
        return Err(stale_site());
    }
    Ok(req.site_bindings)
}

pub(crate) fn validate_indexer_search_command(
    targets: &[store::plugins::PluginCommandTarget],
    payload: &Value,
) -> Result<(), PluginServiceError> {
    let parsed: IndexerSearchPayload = serde_json::from_value(payload.clone())
        .map_err(|e| PluginServiceError::invalid("plugin.invalid_input", e.to_string()))?;
    if parsed.search_term().is_none() {
        return Err(PluginServiceError::invalid(
            "plugin.invalid_input",
            "keyword or query must not be empty",
        ));
    }
    for sid in parsed.site_ids() {
        if !super::command_targets::targets_cover_site(targets, *sid) {
            return Err(PluginServiceError::forbidden(
                "plugin.forbidden",
                "command targets do not cover target site",
            ));
        }
    }
    Ok(())
}

fn checked_sites(
    state: &ApiState,
    bindings: &[PluginIndexerSearchSiteBinding],
) -> Result<Vec<Site>, PluginServiceError> {
    state
        .store
        .with_read_snapshot(&[store::Db::App], Duration::from_millis(500), || {
            bindings
                .iter()
                .map(|binding| {
                    let obs = state
                        .store
                        .observe_site(binding.site_id)?
                        .filter(|obs| binding.matches(obs))
                        .ok_or_else(stale_site)?;
                    Ok(obs.site().clone())
                })
                .collect()
        })?
}

fn reject(phase: &str) -> ExternalEffectStep {
    ExternalEffectStep::Rejected {
        phase: phase.into(),
    }
}

pub(crate) fn execute_indexer_search_command(
    state: &ApiState,
    ctx: &PluginEffectContext<'_>,
) -> ExternalEffectStep {
    if ctx.plugin_id.is_none() {
        return reject("missing-plugin-id");
    }
    let Some(raw) = ctx.payload else {
        return reject("missing-payload");
    };
    let trusted_json = plugin_indexer_search_payload_json(raw);
    // Legacy JSON can still be diagnosed, but never dispatched or rebound.
    let Ok(req) = serde_json::from_slice::<IndexerSearchPayload>(trusted_json.unwrap_or(raw))
    else {
        return reject("invalid-payload");
    };
    let Some(search_term) = req.search_term() else {
        return reject("empty-keyword");
    };
    if !matches!(ctx.subject, PluginSubject::User(_)) {
        return reject("user-subject-required");
    }
    if req
        .site_ids()
        .iter()
        .any(|sid| !super::command_targets::grant_scopes_cover_site(ctx.targets, *sid))
    {
        return reject("target-mismatch");
    }
    if trusted_json.is_none() || !req.bindings_cover_payload() {
        return reject("stale-site-binding");
    }
    let Ok(sites) = checked_sites(state, &req.site_bindings) else {
        return reject("stale-site-binding");
    };
    let page = req.page.unwrap_or(1).clamp(1, 100);
    let allowed = super::hooks_runtime::run_search_before(
        state,
        sites,
        search_term.to_owned(),
        page,
        Vec::new(),
    );
    if allowed.rejected_reason.is_some() || allowed.sites.is_empty() {
        return reject("search-policy-rejected");
    }

    let versions = req
        .site_bindings
        .iter()
        .map(|binding| {
            (
                binding.site_id,
                indexer::ProviderSiteVersion {
                    revision: binding.revision,
                    credential_epoch: &binding.credential_epoch,
                },
            )
        })
        .collect::<HashMap<_, _>>();
    // Hooks may have taken time. Recheck the complete target set before dispatch.
    if checked_sites(state, &req.site_bindings).is_err() {
        return reject("stale-site-binding");
    }
    let snapshot = state.indexer.snapshot();
    let outcome = state.indexer.search_page_categories_at_sites_with_snapshot(
        &snapshot,
        &allowed.sites,
        &allowed.keyword,
        page,
        &allowed.categories,
        &versions,
    );
    if checked_sites(state, &req.site_bindings).is_err() {
        return ExternalEffectStep::Failed {
            phase: "stale-site-binding".into(),
        };
    }
    let candidates = apply_search_results(
        state,
        &allowed.sites,
        &allowed.keyword,
        page,
        &allowed.categories,
        outcome,
    );
    let mut budget = hooks::RescoreBudget::new(&[]);
    let (approved, _) = super::hooks_runtime::run_filter_after(state, candidates, &mut budget);
    // The App writer checks the bindings again atomically when publishing.
    let items: Vec<Value> = approved
        .into_iter()
        .take(50)
        .map(|(it, _)| {
            json!({
                "site_id": it.site_id.to_string(),
                "title": it.title,
                "size_bytes": it.size_bytes,
                "seeders": it.seeders,
                "leechers": it.leechers,
                "published_at": it.upload_time,
                "category": it.category,
                "free": it.free,
                "hr": it.hr,
            })
        })
        .collect();
    let primary_site = allowed.sites.first().map(|site| site.id.to_string());
    let result = serde_json::to_vec(&json!({
        "site_id": primary_site,
        "keyword": allowed.keyword,
        "items": items,
    }))
    .ok();
    ExternalEffectStep::Succeeded { result }
}

// Keep only approved sites, in request order, before the cross-site hook.
fn apply_search_results(
    state: &ApiState,
    sites: &[Site],
    keyword: &str,
    page: u32,
    categories: &[String],
    outcome: indexer::SearchOutcome,
) -> Vec<(Torrent, String)> {
    let mut by_site: HashMap<SiteId, Vec<Torrent>> = HashMap::new();
    for torrent in outcome.torrents {
        by_site.entry(torrent.site_id).or_default().push(torrent);
    }
    let mut after_site = Vec::new();
    for site in sites {
        let Some(torrents) = by_site.remove(&site.id) else {
            continue;
        };
        let (kept, _) = super::hooks_runtime::run_search_site_after(
            state, site, keyword, page, categories, torrents,
        );
        for torrent in kept {
            after_site.push((torrent, site.name.clone()));
        }
    }
    let (after_all, _) =
        super::hooks_runtime::run_search_after(state, after_site, &outcome.failures);
    after_all
}
