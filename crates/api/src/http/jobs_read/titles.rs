//! Resolve only the selected Jobs' display metadata (media titles & plugin names).
use std::collections::{HashMap, HashSet};

use jobs::{JobDef, JobKind, JobScope as Source};
use plugin_package::PluginManifest;

#[derive(Default)]
pub(super) struct DefDisplayMeta {
    pub(super) media_title: Option<String>,
    pub(super) plugin_id: Option<String>,
    pub(super) plugin_name: Option<String>,
    pub(super) task_id: Option<String>,
    pub(super) plugin_task_count: usize,
}

fn source(def: &JobDef) -> Source {
    def.scope
}

fn parse_plugin_task_name(name: &str) -> Option<(String, String)> {
    let rest = name.strip_prefix("plugin:")?;
    let (plugin_id, task_id) = rest.rsplit_once(':')?;
    if plugin_id.is_empty() || task_id.is_empty() {
        return None;
    }
    Some((plugin_id.to_string(), task_id.to_string()))
}

fn plugin_manifest_info(
    store: &crate::Store,
    plugin_id: &str,
    cache: &mut HashMap<String, Option<(String, usize)>>,
) -> Option<(String, usize)> {
    if let Some(cached) = cache.get(plugin_id) {
        return cached.clone();
    }
    let resolved = (|| {
        let plugin = store.get_plugin(plugin_id).ok().flatten()?;
        let version = store
            .get_plugin_version(plugin_id, &plugin.package_hash)
            .ok()
            .flatten()?;
        let manifest: PluginManifest = serde_json::from_str(&version.manifest_json).ok()?;
        let name = manifest.name.trim().to_string();
        if name.is_empty() {
            return None;
        }
        let task_count: usize = manifest.components.iter().map(|c| c.tasks.len()).sum();
        Some((name, task_count))
    })();
    cache.insert(plugin_id.to_string(), resolved.clone());
    resolved
}

fn resolve_plugin_meta(
    store: &crate::Store,
    def: &JobDef,
    cache: &mut HashMap<String, Option<(String, usize)>>,
) -> DefDisplayMeta {
    let binding_pair = match def.scope {
        Source::PluginTask(binding_id) => store
            .get_plugin_task_binding_by_id(binding_id.as_uuid())
            .ok()
            .flatten()
            .map(|b| (b.plugin_id, b.task_id)),
        _ => None,
    }
    .or_else(|| parse_plugin_task_name(&def.name));

    let Some((plugin_id, task_id)) = binding_pair else {
        return DefDisplayMeta::default();
    };
    let (plugin_name, plugin_task_count) = match plugin_manifest_info(store, &plugin_id, cache) {
        Some((name, count)) => (Some(name), count),
        None => (None, 0),
    };
    DefDisplayMeta {
        media_title: None,
        plugin_id: Some(plugin_id),
        plugin_name,
        task_id: Some(task_id),
        plugin_task_count,
    }
}

pub(super) fn single_display_meta(store: &crate::Store, def: &JobDef) -> DefDisplayMeta {
    if def.kind == JobKind::PluginTask || matches!(def.scope, Source::PluginTask(_)) {
        let mut cache = HashMap::new();
        return resolve_plugin_meta(store, def, &mut cache);
    }
    let media_title = match def.scope {
        Source::Subscribe(id) => store
            .get_subscribe(id)
            .ok()
            .flatten()
            .and_then(|subscribe| store.get_media(subscribe.media_id).ok().flatten())
            .map(|media| media.title),
        Source::Media(id) => store.get_media(id).ok().flatten().map(|media| media.title),
        Source::Global | Source::PluginTask(_) | Source::PluginOperation(_) => None,
    };
    DefDisplayMeta {
        media_title,
        ..DefDisplayMeta::default()
    }
}

pub(super) fn selected_display_meta(
    store: &crate::Store,
    selected: &[(JobDef, Option<jobs::Job>, Option<jobs::Job>)],
) -> Result<Vec<DefDisplayMeta>, store::StoreError> {
    let sources = selected
        .iter()
        .map(|(def, _, _)| source(def))
        .collect::<Vec<_>>();
    let subscriptions = sources
        .iter()
        .filter_map(|source| match source {
            Source::Subscribe(id) => Some(*id),
            _ => None,
        })
        .collect::<HashSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    let subscribed_media = store.subscribe_media_batch(&subscriptions)?;
    let ids = sources
        .iter()
        .filter_map(|source| match source {
            Source::Subscribe(id) => subscribed_media.get(id).copied(),
            Source::Media(id) => Some(*id),
            Source::Global | Source::PluginTask(_) | Source::PluginOperation(_) => None,
        })
        .collect::<HashSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    let media = store.media_batch(&ids)?;
    let mut plugin_cache = HashMap::new();
    Ok(selected
        .iter()
        .map(|(def, _, _)| {
            if def.kind == JobKind::PluginTask || matches!(def.scope, Source::PluginTask(_)) {
                return resolve_plugin_meta(store, def, &mut plugin_cache);
            }
            let media_title = match def.scope {
                Source::Subscribe(id) => subscribed_media
                    .get(&id)
                    .and_then(|mid| media.get(mid))
                    .map(|row| row.title.clone()),
                Source::Media(id) => media.get(&id).map(|row| row.title.clone()),
                Source::Global | Source::PluginTask(_) | Source::PluginOperation(_) => None,
            };
            DefDisplayMeta {
                media_title,
                ..DefDisplayMeta::default()
            }
        })
        .collect())
}
