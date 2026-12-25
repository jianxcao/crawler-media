use std::collections::BTreeSet;
use std::str::FromStr;

use domain::{DownloaderId, MediaId, SiteId, UserId};
use serde_json::{Value, json};
use store::Db;

use super::read_scope::{
    EffectiveReadScope, denied_err, evaluate_boost_read_scope, evaluate_ui_read_scope,
};
use super::service::{PluginService, run_app_read};
use super::types::PluginServiceError;
use super::ui_queries::{HandleResolveInput, RevisionInput, require_any_ui_cap};
use super::ui_query_readers::run_db_read;
use crate::management::ApiState;

enum ResolvedTarget {
    Site(Box<store::SiteObservation>),
    OwnedDownload(store::plugins::BoundOwnedDownloadTarget),
    Plain { entity_id: String, revision: i64 },
}

impl ResolvedTarget {
    fn revision(&self) -> i64 {
        match self {
            Self::Site(site) => site.revision(),
            Self::OwnedDownload(t) => t.expected_revision(),
            Self::Plain { revision, .. } => *revision,
        }
    }
}

struct HandleScopes {
    general_dl: EffectiveReadScope,
    boost_dl: EffectiveReadScope,
    plain: EffectiveReadScope,
}

fn evaluate_handle_scopes(
    caps: &BTreeSet<String>,
    grants: &[store::plugins::PluginGrant],
    kind: &str,
    req_caps: &[&str],
) -> Result<HandleScopes, PluginServiceError> {
    let is_download_kind = matches!(kind, "downloader" | "owned_download" | "download_task");
    if is_download_kind {
        let general_dl = if caps.contains("read:downloads") || caps.contains("read:downloaders") {
            evaluate_ui_read_scope(grants, &["read:downloads", "read:downloaders"])
        } else {
            EffectiveReadScope::Denied
        };
        let boost_dl = if caps.contains("read:boost") {
            evaluate_boost_read_scope(grants, None).unwrap_or(EffectiveReadScope::Denied)
        } else {
            EffectiveReadScope::Denied
        };
        if general_dl.is_denied() && boost_dl.is_denied() {
            return Err(denied_err("missing required read grant for handle target"));
        }
        return Ok(HandleScopes {
            general_dl,
            boost_dl,
            plain: EffectiveReadScope::Denied,
        });
    }
    let plain = evaluate_ui_read_scope(grants, req_caps);
    if plain.is_denied() {
        return Err(denied_err("missing required read grant for handle target"));
    }
    Ok(HandleScopes {
        general_dl: EffectiveReadScope::Denied,
        boost_dl: EffectiveReadScope::Denied,
        plain,
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn resolve_ui_handle(
    service: &PluginService,
    state: &ApiState,
    caps: &BTreeSet<String>,
    grants: &[store::plugins::PluginGrant],
    plugin_id: &str,
    generation: i64,
    actor_user_id: UserId,
    q: HandleResolveInput,
) -> Result<Value, PluginServiceError> {
    let expected_rev = q
        .expected_revision
        .map(RevisionInput::into_i64)
        .transpose()?;
    let kind = q.kind.trim().to_string();
    let req_caps = require_handle_kind_cap(caps, &kind)?;
    let scopes = evaluate_handle_scopes(caps, grants, &kind, req_caps)?;
    let raw_id = q.id.trim().to_string();
    let resolved = match kind.as_str() {
        "site" => resolve_site_target(state, &scopes.plain, &raw_id).await?,
        "owned_download" | "download_task" => {
            resolve_download_target(
                state,
                plugin_id,
                &kind,
                &raw_id,
                &scopes.general_dl,
                &scopes.boost_dl,
            )
            .await?
        }
        "downloader" => {
            resolve_downloader_target(
                state,
                actor_user_id,
                &kind,
                &raw_id,
                &scopes.general_dl,
                &scopes.boost_dl,
            )
            .await?
        }
        "media" => resolve_media_target(state, grants, &raw_id).await?,
        _ => {
            check_plain_handle_scope(&scopes.plain, &kind, &raw_id)?;
            let rev = resolve_entity_revision(state, actor_user_id, &kind, &raw_id).await?;
            ResolvedTarget::Plain {
                entity_id: raw_id,
                revision: rev,
            }
        }
    };
    let revision = resolved.revision();
    if let Some(exp) = expected_rev
        && exp != revision
    {
        return Err(PluginServiceError::conflict(
            "plugin.revision_conflict",
            "entity revision mismatch",
        ));
    }
    mint_and_format_handle(
        service,
        plugin_id,
        generation,
        actor_user_id,
        &kind,
        &resolved,
    )
}

async fn resolve_site_target(
    state: &ApiState,
    scope: &EffectiveReadScope,
    raw_id: &str,
) -> Result<ResolvedTarget, PluginServiceError> {
    let sid = SiteId::from_str(raw_id)
        .map_err(|_| PluginServiceError::invalid("plugin.invalid_input", "invalid site id"))?;
    if !scope.covers_site(sid) {
        return Err(denied_err("read grant does not cover target site"));
    }
    let site = run_app_read(state, move |store| Ok(store.observe_site(sid)?))
        .await?
        .ok_or_else(|| PluginServiceError::not_found("site.missing", "site not found"))?;
    Ok(ResolvedTarget::Site(Box::new(site)))
}

async fn resolve_download_target(
    state: &ApiState,
    plugin_id: &str,
    kind: &str,
    raw_id: &str,
    general_dl_scope: &EffectiveReadScope,
    boost_dl_scope: &EffectiveReadScope,
) -> Result<ResolvedTarget, PluginServiceError> {
    let target =
        super::ui_download_handles::resolve_download_handle_target(state, plugin_id, kind, raw_id)
            .await?;
    super::ui_download_handles::authorize_download_handle_target(
        state,
        plugin_id,
        general_dl_scope,
        boost_dl_scope,
        &target,
    )
    .await?;
    Ok(match target {
        super::ui_download_handles::ResolvedDownloadTarget::OwnedDownload(t) => {
            ResolvedTarget::OwnedDownload(t)
        }
        super::ui_download_handles::ResolvedDownloadTarget::Plain {
            entity_id,
            revision,
        } => ResolvedTarget::Plain {
            entity_id,
            revision,
        },
    })
}

async fn resolve_downloader_target(
    state: &ApiState,
    actor_user_id: UserId,
    kind: &str,
    raw_id: &str,
    general_dl_scope: &EffectiveReadScope,
    boost_dl_scope: &EffectiveReadScope,
) -> Result<ResolvedTarget, PluginServiceError> {
    let did = DownloaderId::from_str(raw_id).map_err(|_| {
        PluginServiceError::invalid("plugin.invalid_input", "invalid downloader id")
    })?;
    if !general_dl_scope.covers_downloader(did) && !boost_dl_scope.covers_downloader(did) {
        return Err(denied_err("read grant does not cover target downloader"));
    }
    let rev = resolve_entity_revision(state, actor_user_id, kind, raw_id).await?;
    Ok(ResolvedTarget::Plain {
        entity_id: raw_id.to_string(),
        revision: rev,
    })
}

async fn resolve_media_target(
    state: &ApiState,
    grants: &[store::plugins::PluginGrant],
    raw_id: &str,
) -> Result<ResolvedTarget, PluginServiceError> {
    let has_global_catalog = matches!(
        evaluate_ui_read_scope(grants, &["read:catalog"]),
        EffectiveReadScope::Global
    );
    let allowed_libs = if has_global_catalog {
        None
    } else {
        let lib_scope = evaluate_ui_read_scope(grants, &["read:library"]);
        let set = lib_scope.allowed_library_set().map_err(denied_err)?;
        Some(set)
    };
    let mid = MediaId::from_str(raw_id)
        .map_err(|_| PluginServiceError::invalid("plugin.invalid_input", "invalid media id"))?;
    let (exists, allowed) = run_db_read(state, &[Db::Library], move |store| {
        if store.get_media(mid)?.is_none() {
            return Ok((false, false));
        }
        let ok = match allowed_libs {
            None => true,
            Some(ref filter_set) => {
                let mut visible_cache = std::collections::HashMap::<String, bool>::new();
                let mut found = false;
                for fc in store.file_coverage_for_media(mid)? {
                    let lib_key = fc.file.library_id.to_string();
                    if !filter_set.as_ref().is_none_or(|set| set.contains(&lib_key)) {
                        continue;
                    }
                    let accepts = match visible_cache.get(&lib_key) {
                        Some(&v) => v,
                        None => {
                            let v = store.library_accepts_work(&lib_key)?;
                            visible_cache.insert(lib_key.clone(), v);
                            v
                        }
                    };
                    if accepts {
                        found = true;
                        break;
                    }
                }
                found
            }
        };
        Ok((true, ok))
    })
    .await?;
    if !exists {
        return Err(PluginServiceError::not_found(
            "media.missing",
            "media not found",
        ));
    }
    if !allowed {
        return Err(denied_err("read grant does not cover target media library"));
    }
    Ok(ResolvedTarget::Plain {
        entity_id: raw_id.to_string(),
        revision: 1,
    })
}

fn mint_and_format_handle(
    service: &PluginService,
    plugin_id: &str,
    generation: i64,
    actor_user_id: UserId,
    kind: &str,
    resolved: &ResolvedTarget,
) -> Result<Value, PluginServiceError> {
    let revision = resolved.revision();
    let uid = actor_user_id.to_string();
    let (handle, expires_at) = match resolved {
        ResolvedTarget::Site(site) => service
            .ui_handles()
            .mint_site(plugin_id, generation, &uid, site)?,
        ResolvedTarget::OwnedDownload(target) => service
            .ui_handles()
            .mint_owned_download(plugin_id, generation, &uid, target)?,
        ResolvedTarget::Plain {
            entity_id,
            revision,
        } => service
            .ui_handles()
            .mint(plugin_id, generation, &uid, kind, entity_id, *revision)?,
    };
    let (target_id, target_kind, downloader_id) = match resolved {
        ResolvedTarget::Site(site) => (site.site().id.to_string(), None, None),
        ResolvedTarget::OwnedDownload(target) => match target {
            store::plugins::BoundOwnedDownloadTarget::TaskFact {
                task_fact_id,
                downloader_id,
                ..
            } => (
                task_fact_id.clone(),
                Some("task_fact"),
                Some(downloader_id.to_string()),
            ),
            store::plugins::BoundOwnedDownloadTarget::Ownership {
                operation_id,
                downloader_id,
                ..
            } => (
                operation_id.clone(),
                Some("ownership"),
                Some(downloader_id.to_string()),
            ),
        },
        ResolvedTarget::Plain { entity_id, .. } => (entity_id.clone(), None, None),
    };
    let mut out = json!({
        "handle": handle,
        "kind": kind,
        "target_id": target_id,
        "revision": revision,
        "expires_at": expires_at,
    });
    if let (Some(obj), Some(tk)) = (out.as_object_mut(), target_kind) {
        obj.insert("target_kind".into(), json!(tk));
    }
    if let (Some(obj), Some(dl)) = (out.as_object_mut(), downloader_id) {
        obj.insert("downloader_id".into(), json!(dl));
    }
    Ok(out)
}

fn check_plain_handle_scope(
    scope: &EffectiveReadScope,
    kind: &str,
    raw_id: &str,
) -> Result<(), PluginServiceError> {
    match kind {
        "downloader" => {
            let did = DownloaderId::from_str(raw_id).map_err(|_| {
                PluginServiceError::invalid("plugin.invalid_input", "invalid downloader id")
            })?;
            if !scope.covers_downloader(did) {
                return Err(denied_err("read grant does not cover target downloader"));
            }
        }
        "library" | "subscribe" if !scope.covers_object(kind, raw_id) => {
            return Err(denied_err(format!(
                "read grant does not cover target {kind}"
            )));
        }
        _ => {}
    }
    Ok(())
}

fn require_handle_kind_cap(
    caps: &BTreeSet<String>,
    kind: &str,
) -> Result<&'static [&'static str], PluginServiceError> {
    let required: &'static [&'static str] = match kind {
        "site" => &["read:sites"],
        "downloader" | "owned_download" | "download_task" => {
            &["read:downloads", "read:downloaders", "read:boost"]
        }
        "library" => &["read:library", "read:libraries"],
        "media" => &["read:library", "read:catalog"],
        "subscribe" => &["read:subscribes"],
        other => {
            return Err(PluginServiceError::invalid(
                "plugin.invalid_input",
                format!("unsupported handle kind `{other}`"),
            ));
        }
    };
    require_any_ui_cap(caps, required)?;
    Ok(required)
}

async fn resolve_entity_revision(
    state: &ApiState,
    actor_user_id: UserId,
    kind: &str,
    raw_id: &str,
) -> Result<i64, PluginServiceError> {
    match kind {
        "downloader" => {
            let did = DownloaderId::from_str(raw_id).map_err(|_| {
                PluginServiceError::invalid("plugin.invalid_input", "invalid downloader id")
            })?;
            let _ = run_app_read(state, move |store| Ok(store.get_downloader(did)?))
                .await?
                .ok_or_else(|| {
                    PluginServiceError::not_found("downloader.missing", "downloader not found")
                })?;
            Ok(1)
        }
        "library" => {
            let lid = domain::LibraryId::from_str(raw_id).map_err(|_| {
                PluginServiceError::invalid("plugin.invalid_input", "invalid library id")
            })?;
            let lid_s = lid.to_string();
            run_db_read(state, &[Db::Library], move |store| {
                if !store.library_accepts_work(&lid_s)? {
                    return Ok(None);
                }
                store.get_library(&lid_s)
            })
            .await?
            .ok_or_else(|| PluginServiceError::not_found("library.missing", "library not found"))?;
            Ok(1)
        }
        "media" => {
            let mid = MediaId::from_str(raw_id).map_err(|_| {
                PluginServiceError::invalid("plugin.invalid_input", "invalid media id")
            })?;
            run_db_read(state, &[Db::Library], move |store| store.get_media(mid))
                .await?
                .ok_or_else(|| PluginServiceError::not_found("media.missing", "media not found"))?;
            Ok(1)
        }
        "subscribe" => {
            let sid = domain::SubscribeId::from_str(raw_id).map_err(|_| {
                PluginServiceError::invalid("plugin.invalid_input", "invalid subscribe id")
            })?;
            let (sub, revision) = run_db_read(state, &[Db::Subscribe], move |store| {
                store.get_subscribe_with_revision(sid)
            })
            .await?
            .ok_or_else(|| {
                PluginServiceError::not_found("subscribe.missing", "subscribe not found")
            })?;
            if sub.user_id != actor_user_id {
                return Err(denied_err("subscribe does not belong to actor"));
            }
            Ok(revision)
        }
        other => Err(PluginServiceError::invalid(
            "plugin.invalid_input",
            format!("unsupported handle kind `{other}`"),
        )),
    }
}
