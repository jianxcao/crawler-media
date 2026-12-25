use store::Db;
use store::download_operations::BoostTaskState;
use store::plugins::BoundOwnedDownloadTarget;

use super::types::PluginServiceError;
use super::ui_query_readers::run_db_read;
use crate::management::ApiState;

pub(super) enum ResolvedDownloadTarget {
    OwnedDownload(BoundOwnedDownloadTarget),
    Plain { entity_id: String, revision: i64 },
}

fn validate_bound_target(
    target: BoundOwnedDownloadTarget,
) -> Result<BoundOwnedDownloadTarget, PluginServiceError> {
    if let BoundOwnedDownloadTarget::Ownership {
        ref operation_id,
        ref ownership_tag,
        ..
    } = target
        && (operation_id.trim().is_empty() || ownership_tag.trim().is_empty())
    {
        return Err(PluginServiceError::conflict(
            "plugin.stale_handle",
            "download task lacks stable identity; select it again",
        ));
    }
    Ok(target)
}

fn fact_to_target(
    is_owned_only: bool,
    tf: store::download_operations::BoostTaskFactRecord,
) -> ResolvedDownloadTarget {
    if is_owned_only {
        ResolvedDownloadTarget::OwnedDownload(BoundOwnedDownloadTarget::TaskFact {
            task_fact_id: tf.task_fact_id,
            downloader_id: tf.downloader_id,
            expected_revision: tf.revision,
        })
    } else {
        ResolvedDownloadTarget::Plain {
            entity_id: tf.task_fact_id,
            revision: tf.revision,
        }
    }
}

pub(super) async fn resolve_download_handle_target(
    state: &ApiState,
    plugin_id: &str,
    kind: &str,
    raw_id: &str,
) -> Result<ResolvedDownloadTarget, PluginServiceError> {
    if raw_id.is_empty() || raw_id.len() > 256 {
        return Err(PluginServiceError::invalid(
            "plugin.invalid_input",
            "invalid handle target id",
        ));
    }
    let pid = plugin_id.to_string();
    let id_owned = raw_id.to_string();
    let is_owned_only = kind == "owned_download";
    run_db_read(state, &[Db::Subscribe], move |store| {
        if !is_owned_only
            && let Some(op) = store.get_download_operation(&id_owned)?
            && op.plugin_id.as_deref() == Some(pid.as_str())
        {
            return Ok(Some(Ok(ResolvedDownloadTarget::Plain {
                entity_id: op.operation_id,
                revision: op.revision,
            })));
        }
        // Exact PK lookup takes precedence over alias matching; a foreign or
        // cleaned PK match must fail closed instead of binding another row.
        if let Some(tf) = store.get_boost_task_fact(&id_owned)? {
            if tf.plugin_id != pid || tf.state == BoostTaskState::Cleaned {
                return Ok(None);
            }
            return Ok(Some(Ok(fact_to_target(is_owned_only, tf))));
        }
        let candidates = store.owned_download_candidates(&pid, &id_owned)?;
        let only = match candidates.as_slice() {
            [] => return Ok(None),
            [single] => single.clone(),
            _ => {
                return Ok(Some(Err(PluginServiceError::conflict(
                    "plugin.stale_handle",
                    "multiple download tasks match this alias; use exact task ID",
                ))));
            }
        };
        let target = if is_owned_only {
            validate_bound_target(only).map(ResolvedDownloadTarget::OwnedDownload)
        } else {
            Ok(ResolvedDownloadTarget::Plain {
                entity_id: only.display_id().to_string(),
                revision: only.expected_revision(),
            })
        };
        Ok(Some(target))
    })
    .await?
    .ok_or_else(|| {
        PluginServiceError::not_found(
            "plugin.task_missing",
            "owned download task not found for plugin",
        )
    })?
}

/// Verify the resolved download handle's actual `(site_id, downloader_id)` target is
/// covered by the caller's separate general or plugin-owned boost read grants before minting a UI handle.
pub(super) async fn authorize_download_handle_target(
    state: &ApiState,
    plugin_id: &str,
    general_scope: &super::read_scope::EffectiveReadScope,
    boost_scope: &super::read_scope::EffectiveReadScope,
    target: &ResolvedDownloadTarget,
) -> Result<(), PluginServiceError> {
    if matches!(general_scope, super::read_scope::EffectiveReadScope::Global) {
        return Ok(());
    }
    let pid = plugin_id.to_string();
    let (tf_id, op_id, dl_hint) = match target {
        ResolvedDownloadTarget::OwnedDownload(BoundOwnedDownloadTarget::TaskFact {
            task_fact_id,
            downloader_id,
            ..
        }) => (Some(task_fact_id.clone()), None, Some(*downloader_id)),
        ResolvedDownloadTarget::OwnedDownload(BoundOwnedDownloadTarget::Ownership {
            operation_id,
            downloader_id,
            ..
        }) => (None, Some(operation_id.clone()), Some(*downloader_id)),
        ResolvedDownloadTarget::Plain { entity_id, .. } => {
            (Some(entity_id.clone()), Some(entity_id.clone()), None)
        }
    };
    let resolved: Option<(Option<domain::SiteId>, domain::DownloaderId, bool)> =
        run_db_read(state, &[Db::Subscribe], move |store| {
            if let Some(tid) = tf_id.as_deref()
                && let Some(tf) = store.get_boost_task_fact(tid)?
            {
                return Ok(Some((tf.site_id, tf.downloader_id, tf.plugin_id == pid)));
            }
            if let Some(oid) = op_id.as_deref()
                && let Some(op) = store.get_download_operation(oid)?
                && let Some(dl) = op.downloader_id.or(dl_hint)
            {
                let is_boost_owned =
                    op.plugin_id.as_deref() == Some(pid.as_str()) && op.source_kind == "boost";
                return Ok(Some((op.site_id, dl, is_boost_owned)));
            }
            Ok(None)
        })
        .await?;
    let Some((site_id, dl_id, is_boost_owned)) = resolved else {
        return Err(super::read_scope::denied_err(
            "read grant could not verify download handle target",
        ));
    };
    let allowed = general_scope.covers_download_target(site_id, dl_id)
        || (is_boost_owned && boost_scope.covers_download_target(site_id, dl_id));
    if !allowed {
        return Err(super::read_scope::denied_err(
            "read grant does not cover target download",
        ));
    }
    Ok(())
}
