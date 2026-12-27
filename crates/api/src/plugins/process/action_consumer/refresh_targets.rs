//! Target directory resolution for `library_refresh` plugin actions.
//!
//! Strictly distinguishes unmatched paths, accessible directories (including
//! deepest existing ancestor for deleted files), and temporarily unavailable
//! configured roots so offline mounts are never folded into "no match" or
//! widened into a full-library scan.

use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

use plugin_host::Invocation;
use store::plugins::{PluginActionOutcome, PluginGrant};

use super::super::supervisor::ReadyInstance;
use super::admission::recheck_before_side_effect;
use super::{ActionDecision, has_scoped_command_grant, rejected_refresh};
use crate::http::store_wait::store_read;
use crate::management::ApiState;

#[derive(Debug)]
pub(super) enum RefreshTarget {
    Unmatched,
    Directory(PathBuf),
    Unavailable(std::io::Error),
}

pub(super) fn is_safe_relative_path(raw: &str) -> bool {
    if raw.is_empty() || raw.contains('\\') || raw.chars().any(char::is_control) {
        return false;
    }
    let p = Path::new(raw);
    !p.is_absolute() && p.components().all(|c| matches!(c, Component::Normal(_)))
}

pub(super) fn is_safe_abs_path(raw: &str) -> bool {
    if raw.is_empty() || raw.chars().any(char::is_control) {
        return false;
    }
    let p = Path::new(raw);
    p.is_absolute() && !p.components().any(|c| matches!(c, Component::ParentDir))
}

pub(super) fn push_unique_dir(dirs: &mut Vec<PathBuf>, dir: PathBuf) {
    if !dirs.contains(&dir) {
        dirs.push(dir);
    }
}

/// Resolve a file or directory path inside `root` to the deepest existing directory inside `root`.
/// Must run on a blocking thread.
pub(super) fn resolve_scan_target_dir(root: &Path, candidate: &Path) -> RefreshTarget {
    if !candidate.starts_with(root) {
        return RefreshTarget::Unmatched;
    }
    // Check the configured root first so an offline/unreadable root never gets
    // folded into "unmatched" or silently dropped.
    match std::fs::metadata(root) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => {
            return RefreshTarget::Unavailable(std::io::Error::other(
                "library root is not a directory",
            ));
        }
        Err(err) => return RefreshTarget::Unavailable(err),
    }
    match std::fs::metadata(candidate) {
        Ok(meta) if meta.is_dir() => return RefreshTarget::Directory(candidate.to_path_buf()),
        Ok(_) => {}
        Err(err) if err.kind() != ErrorKind::NotFound => {
            return RefreshTarget::Unavailable(err);
        }
        Err(_) => {}
    }
    let mut cur = candidate.parent();
    while let Some(dir) = cur {
        if !dir.starts_with(root) {
            break;
        }
        match std::fs::metadata(dir) {
            Ok(meta) if meta.is_dir() => return RefreshTarget::Directory(dir.to_path_buf()),
            Ok(_) => {
                return RefreshTarget::Unavailable(std::io::Error::other(
                    "ancestor path is not a directory",
                ));
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {
                if dir == root {
                    return RefreshTarget::Unavailable(err);
                }
                cur = dir.parent();
            }
            Err(err) => return RefreshTarget::Unavailable(err),
        }
    }
    RefreshTarget::Directory(root.to_path_buf())
}

fn match_paths_to_roots(
    all_roots: &[store::LibraryRoot],
    paths: &[String],
) -> (Vec<(String, PathBuf, PathBuf)>, Vec<String>) {
    let mut matched = Vec::new();
    let mut matched_libs = Vec::new();
    for raw in paths {
        let candidate = Path::new(raw);
        let Some(best_root) = all_roots
            .iter()
            .filter(|r| candidate.starts_with(Path::new(&r.path)))
            .max_by_key(|r| Path::new(&r.path).components().count())
        else {
            continue;
        };
        if !matched_libs.contains(&best_root.library_id) {
            matched_libs.push(best_root.library_id.clone());
        }
        matched.push((
            best_root.library_id.clone(),
            PathBuf::from(&best_root.path),
            candidate.to_path_buf(),
        ));
    }
    (matched, matched_libs)
}

async fn resolve_path_refresh_targets(
    matched: Vec<(String, PathBuf, PathBuf)>,
) -> Option<Vec<(String, Vec<PathBuf>)>> {
    let resolve_res = tokio::task::spawn_blocking(move || {
        let mut targets_by_lib: Vec<(String, Vec<PathBuf>)> = Vec::new();
        for (lib_id, root_path, candidate) in matched {
            let target_dir = match resolve_scan_target_dir(&root_path, &candidate) {
                RefreshTarget::Directory(dir) => dir,
                RefreshTarget::Unmatched => continue,
                RefreshTarget::Unavailable(err) => return Err((lib_id, root_path, err)),
            };
            if let Some((_, list)) = targets_by_lib.iter_mut().find(|(lid, _)| lid == &lib_id) {
                push_unique_dir(list, target_dir);
            } else {
                targets_by_lib.push((lib_id, vec![target_dir]));
            }
        }
        Ok(targets_by_lib)
    })
    .await;
    match resolve_res {
        Ok(Ok(groups)) => Some(groups),
        Ok(Err((lib_id, root_path, err))) => {
            tracing::warn!(
                library_id = %lib_id,
                root = %root_path.display(),
                error = %err,
                "configured library root temporarily unavailable; keeping library_refresh unacked"
            );
            None
        }
        Err(err) => {
            tracing::warn!(error = %err, "library_refresh target resolution interrupted; retrying");
            None
        }
    }
}

fn map_refresh_enqueue_outcome(
    plugin_id: &str,
    action_id: &str,
    primary_lib: String,
    root_id: Option<String>,
    first_path: Option<String>,
    enqueue_res: Result<
        Result<store::PluginRefreshActionOutcome, crate::scan_operations::ScanEnqueueError>,
        tokio::task::JoinError,
    >,
) -> Option<ActionDecision> {
    use crate::scan_operations::ScanEnqueueError as E;
    match enqueue_res {
        Ok(Ok(store::PluginRefreshActionOutcome::Accepted(_))) => Some(ActionDecision {
            outcome: PluginActionOutcome::Applied,
            detail: None,
            action_kind: "library_refresh",
            library_id: Some(primary_lib),
            root_id,
            relative_path: first_path,
        }),
        Ok(Ok(store::PluginRefreshActionOutcome::Replayed(rec))) => Some(ActionDecision {
            outcome: PluginActionOutcome::Applied,
            detail: rec.detail,
            action_kind: "library_refresh",
            library_id: rec.primary_library_id.or(Some(primary_lib)),
            root_id,
            relative_path: first_path,
        }),
        Ok(Ok(store::PluginRefreshActionOutcome::Conflict)) => Some(rejected_refresh(
            "conflicting library_refresh replay targets",
            Some(primary_lib),
            root_id,
            first_path,
        )),
        Ok(Err(err @ (E::Busy | E::Reconfiguring | E::StorageUnavailable(_) | E::Internal(_)))) => {
            tracing::warn!(
                plugin_id,
                action_id,
                library_id = %primary_lib,
                ?err,
                "library_refresh transient enqueue failure; keeping action pending for retry"
            );
            None
        }
        Ok(Err(E::NotFound(err))) => {
            tracing::warn!(plugin_id, action_id, library_id = %primary_lib, %err, "library_refresh target missing");
            Some(rejected_refresh(
                "target library not found",
                Some(primary_lib),
                root_id,
                first_path,
            ))
        }
        Ok(Err(E::Conflict(err))) => {
            tracing::warn!(plugin_id, action_id, library_id = %primary_lib, %err, "library_refresh target conflict");
            Some(rejected_refresh(
                "library_refresh target conflict",
                Some(primary_lib),
                root_id,
                first_path,
            ))
        }
        Err(err) => {
            tracing::warn!(
                plugin_id,
                action_id,
                library_id = %primary_lib,
                error = %err,
                "library_refresh scan enqueue interrupted; retrying"
            );
            None
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn enqueue_multi_library_refresh(
    state: &ApiState,
    plugin_id: &str,
    source: &ReadyInstance,
    inv: &Invocation,
    action_id: &str,
    request_digest: &str,
    targets_by_lib: Vec<(String, Vec<PathBuf>)>,
    first_path: Option<String>,
) -> Option<ActionDecision> {
    let first_lib = targets_by_lib[0].0.clone();
    if !recheck_before_side_effect(state, plugin_id, source, inv, None).await {
        return None;
    }
    for (lib_id, _) in &targets_by_lib {
        if !recheck_before_side_effect(state, plugin_id, source, inv, Some(lib_id)).await {
            return None;
        }
    }
    let items: Vec<crate::scan_operations::PluginRefreshLibraryTarget> = targets_by_lib
        .into_iter()
        .map(
            |(library_id, targets)| crate::scan_operations::PluginRefreshLibraryTarget {
                library_id,
                root_id: None,
                targets,
            },
        )
        .collect();
    let enqueue_state = state.clone();
    let pid_enq = plugin_id.to_string();
    let aid_enq = action_id.to_string();
    let digest_enq = request_digest.to_string();
    let enqueue_res = tokio::task::spawn_blocking(move || {
        enqueue_state
            .scan_coordinator
            .enqueue_plugin_refresh_action(&enqueue_state, &pid_enq, &aid_enq, &digest_enq, items)
    })
    .await;
    map_refresh_enqueue_outcome(
        plugin_id,
        action_id,
        first_lib,
        None,
        first_path,
        enqueue_res,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn execute_path_based_refresh(
    state: &ApiState,
    plugin_id: &str,
    source: &ReadyInstance,
    inv: &Invocation,
    action_id: &str,
    request_digest: &str,
    grants: &[PluginGrant],
    paths: Vec<String>,
) -> Option<ActionDecision> {
    if paths.iter().any(|p| !is_safe_abs_path(p)) {
        return Some(rejected_refresh(
            "invalid paths entry",
            None,
            None,
            paths.first().cloned(),
        ));
    }
    let all_roots = match store_read(state, &[store::Db::Library], |store| {
        store.list_library_roots()
    })
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(err)) => {
            tracing::warn!(error = %err, "path-based library_refresh root lookup failed; retrying");
            return None;
        }
        Err(_) => return None,
    };
    // Match against configured roots purely in memory and validate all grants
    // before touching the filesystem, so offline mounts never hide permission errors.
    let (matched, matched_libs) = match_paths_to_roots(&all_roots, &paths);
    if matched.is_empty() {
        return Some(ActionDecision {
            outcome: PluginActionOutcome::Applied,
            detail: Some("no matching library root for paths".into()),
            action_kind: "library_refresh",
            library_id: None,
            root_id: None,
            relative_path: paths.first().cloned(),
        });
    }
    for lib_id in &matched_libs {
        if !has_scoped_command_grant(grants, "command:library.refresh", lib_id) {
            return Some(rejected_refresh(
                format!("missing command:library.refresh grant for library {lib_id}"),
                Some(lib_id.clone()),
                None,
                paths.first().cloned(),
            ));
        }
    }
    let targets_by_lib = resolve_path_refresh_targets(matched).await?;
    if targets_by_lib.is_empty() {
        return Some(ActionDecision {
            outcome: PluginActionOutcome::Applied,
            detail: Some("no matching library root for paths".into()),
            action_kind: "library_refresh",
            library_id: None,
            root_id: None,
            relative_path: paths.first().cloned(),
        });
    }
    enqueue_multi_library_refresh(
        state,
        plugin_id,
        source,
        inv,
        action_id,
        request_digest,
        targets_by_lib,
        paths.first().cloned(),
    )
    .await
}

async fn resolve_explicit_refresh_root(
    state: &ApiState,
    library_id: &str,
    root_id: Option<&str>,
    has_rels: bool,
) -> Option<Result<Option<PathBuf>, &'static str>> {
    let lib_chk = library_id.to_string();
    let root_chk = root_id.map(str::to_string);
    match store_read(state, &[store::Db::Library], move |store| {
        let Some(lib) = store.get_library(&lib_chk)? else {
            return Ok::<_, store::StoreError>(Err("library not found"));
        };
        let lib_roots: Vec<_> = store
            .list_library_roots()?
            .into_iter()
            .filter(|r| r.library_id == lib.id)
            .collect();
        let selected_root = if let Some(rid) = root_chk.as_deref() {
            match lib_roots.iter().find(|r| r.id == rid) {
                Some(r) => Some(PathBuf::from(&r.path)),
                None => return Ok(Err("root_id does not belong to library_id")),
            }
        } else if has_rels {
            match lib_roots.len() {
                1 => Some(PathBuf::from(&lib_roots[0].path)),
                0 => return Ok(Err("library has no roots")),
                _ => return Ok(Err("ambiguous_root: root_id required for relative_paths")),
            }
        } else {
            lib_roots.first().map(|r| PathBuf::from(&r.path))
        };
        Ok(Ok(selected_root))
    })
    .await
    {
        Ok(Ok(result)) => Some(result),
        Ok(Err(err)) => {
            tracing::warn!(library_id, error = %err, "library_refresh lookup failed; retrying");
            None
        }
        Err(_) => None,
    }
}

async fn resolve_explicit_refresh_targets(
    library_id: &str,
    selected_root: Option<PathBuf>,
    has_explicit_root: bool,
    relative_paths: &[String],
) -> Option<Result<Vec<PathBuf>, &'static str>> {
    if !relative_paths.is_empty() {
        let Some(root_path) = selected_root else {
            return Some(Err("library has no roots"));
        };
        let rels = relative_paths.to_vec();
        let res = tokio::task::spawn_blocking(move || {
            let mut resolved = Vec::new();
            for rel in &rels {
                match resolve_scan_target_dir(&root_path, &root_path.join(rel)) {
                    RefreshTarget::Directory(dir) => push_unique_dir(&mut resolved, dir),
                    RefreshTarget::Unavailable(err) => return Err((root_path, err)),
                    RefreshTarget::Unmatched => {}
                }
            }
            Ok(resolved)
        })
        .await;
        return match res {
            Ok(Ok(dirs)) if dirs.is_empty() => None,
            Ok(Ok(dirs)) => Some(Ok(dirs)),
            Ok(Err((root_path, err))) => {
                tracing::warn!(library_id, root = %root_path.display(), error = %err,
                    "explicit library_refresh root temporarily unavailable; never widening to full scan");
                None
            }
            Err(err) => {
                tracing::warn!(library_id, error = %err, "explicit library_refresh target resolution interrupted");
                None
            }
        };
    }
    if has_explicit_root {
        let Some(root_path) = selected_root else {
            return Some(Err("library has no roots"));
        };
        let res = tokio::task::spawn_blocking(move || {
            let outcome = resolve_scan_target_dir(&root_path, &root_path);
            (root_path, outcome)
        })
        .await;
        return match res {
            Ok((_, RefreshTarget::Directory(dir))) => Some(Ok(vec![dir])),
            Ok((root_path, RefreshTarget::Unavailable(err))) => {
                tracing::warn!(library_id, root = %root_path.display(), error = %err,
                    "selected root_id temporarily unavailable; never widening to full scan");
                None
            }
            Ok((_, RefreshTarget::Unmatched)) => {
                Some(Err("selected root_id could not be resolved"))
            }
            Err(err) => {
                tracing::warn!(library_id, error = %err, "selected root_id resolution interrupted");
                None
            }
        };
    }
    Some(Ok(Vec::new()))
}

#[allow(clippy::too_many_arguments)]
async fn enqueue_explicit_refresh(
    state: &ApiState,
    plugin_id: &str,
    source: &ReadyInstance,
    inv: &Invocation,
    action_id: &str,
    request_digest: &str,
    library_id: String,
    root_id: Option<String>,
    first_rel: Option<String>,
    targets: Vec<PathBuf>,
) -> Option<ActionDecision> {
    if !recheck_before_side_effect(state, plugin_id, source, inv, Some(&library_id)).await {
        return None;
    }
    let items = vec![crate::scan_operations::PluginRefreshLibraryTarget {
        library_id: library_id.clone(),
        root_id: root_id.clone(),
        targets,
    }];
    let enqueue_state = state.clone();
    let pid_enq = plugin_id.to_string();
    let aid_enq = action_id.to_string();
    let digest_enq = request_digest.to_string();
    let enqueue_res = tokio::task::spawn_blocking(move || {
        enqueue_state
            .scan_coordinator
            .enqueue_plugin_refresh_action(&enqueue_state, &pid_enq, &aid_enq, &digest_enq, items)
    })
    .await;
    map_refresh_enqueue_outcome(
        plugin_id,
        action_id,
        library_id,
        root_id,
        first_rel,
        enqueue_res,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn execute_explicit_library_refresh(
    state: &ApiState,
    plugin_id: &str,
    source: &ReadyInstance,
    inv: &Invocation,
    action_id: &str,
    request_digest: &str,
    grants: &[PluginGrant],
    library_id: String,
    root_id: Option<String>,
    relative_paths: Vec<String>,
) -> Option<ActionDecision> {
    let first_rel = relative_paths.first().cloned();
    if !has_scoped_command_grant(grants, "command:library.refresh", &library_id) {
        return Some(rejected_refresh(
            "missing command:library.refresh grant for target library",
            Some(library_id),
            root_id,
            first_rel,
        ));
    }
    if relative_paths.iter().any(|p| !is_safe_relative_path(p)) {
        return Some(rejected_refresh(
            "invalid relative_paths entry",
            Some(library_id),
            root_id,
            first_rel,
        ));
    }
    let selected_root = match resolve_explicit_refresh_root(
        state,
        &library_id,
        root_id.as_deref(),
        !relative_paths.is_empty(),
    )
    .await?
    {
        Ok(root) => root,
        Err(msg) => return Some(rejected_refresh(msg, Some(library_id), root_id, first_rel)),
    };
    let targets = match resolve_explicit_refresh_targets(
        &library_id,
        selected_root,
        root_id.is_some(),
        &relative_paths,
    )
    .await?
    {
        Ok(dirs) => dirs,
        Err(msg) => return Some(rejected_refresh(msg, Some(library_id), root_id, first_rel)),
    };
    enqueue_explicit_refresh(
        state,
        plugin_id,
        source,
        inv,
        action_id,
        request_digest,
        library_id,
        root_id,
        first_rel,
        targets,
    )
    .await
}
