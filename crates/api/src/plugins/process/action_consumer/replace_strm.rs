//! Validation and execution for `replace_with_strm` actions from managed process plugins.

use std::str::FromStr;

use domain::{FileVersion, LedgerId, LibraryId};
use plugin_host::Invocation;
use store::plugins::{PluginActionOutcome, PluginGrant};

use super::super::supervisor::ReadyInstance;
use super::admission::recheck_before_side_effect;
use super::{ActionDecision, has_scoped_command_grant};
use crate::management::ApiState;
use crate::strm_transition::{
    ActionPermit, ReplaceWithStrmError, ReplaceWithStrmOutcome, ReplaceWithStrmRequest,
    replace_from_action,
};

pub(super) struct ReplaceStrmInput {
    pub(super) action_id: String,
    pub(super) library_id: String,
    pub(super) root_id: Option<String>,
    pub(super) file_id: Option<String>,
    pub(super) file_revision: Option<i64>,
    pub(super) source_version: Option<String>,
    pub(super) relative_path: String,
    pub(super) strm_url: String,
    pub(super) delete_local: bool,
    pub(super) expected_size_bytes: Option<u64>,
}

fn rejected(
    detail: impl Into<String>,
    library_id: String,
    root_id: Option<String>,
    relative_path: String,
) -> ActionDecision {
    ActionDecision {
        outcome: PluginActionOutcome::Rejected,
        detail: Some(detail.into()),
        action_kind: "replace_with_strm",
        library_id: Some(library_id),
        root_id,
        relative_path: Some(relative_path),
    }
}

fn build_request(
    grants: &[PluginGrant],
    input: ReplaceStrmInput,
) -> Result<(String, ReplaceWithStrmRequest), Box<ActionDecision>> {
    let rej = |msg: &str, lib: String, root: Option<String>, rel: String| {
        Err(Box::new(rejected(msg, lib, root, rel)))
    };
    if !has_scoped_command_grant(
        grants,
        "command:library.replace-with-strm",
        &input.library_id,
    ) {
        return rej(
            "missing command:library.replace-with-strm grant for target library",
            input.library_id,
            input.root_id,
            input.relative_path,
        );
    }
    let Ok(lib) = LibraryId::from_str(&input.library_id) else {
        return rej(
            "invalid library_id",
            input.library_id,
            input.root_id,
            input.relative_path,
        );
    };
    let (Some(raw_file_id), Some(revision), Some(src_ver)) =
        (input.file_id, input.file_revision, input.source_version)
    else {
        return rej(
            "replace_with_strm requires file_id, file_revision, and source_version",
            input.library_id,
            input.root_id,
            input.relative_path,
        );
    };
    let Ok(expected_file_id) = LedgerId::from_str(raw_file_id.trim()) else {
        return rej(
            "invalid file_id",
            input.library_id,
            input.root_id,
            input.relative_path,
        );
    };
    if revision <= 0 || src_ver.trim().is_empty() {
        return rej(
            "invalid file_revision or source_version",
            input.library_id,
            input.root_id,
            input.relative_path,
        );
    }
    Ok((
        input.action_id,
        ReplaceWithStrmRequest {
            library_id: lib,
            root_id: input.root_id,
            relative_path: input.relative_path,
            expected_file_id,
            expected_version: FileVersion {
                revision,
                source_version: src_ver,
            },
            strm_url: input.strm_url,
            delete_local: input.delete_local,
            expected_size_bytes: input.expected_size_bytes,
        },
    ))
}

pub(super) async fn execute_replace_with_strm(
    state: &ApiState,
    plugin_id: &str,
    source: &ReadyInstance,
    inv: &Invocation,
    grants: &[PluginGrant],
    input: ReplaceStrmInput,
) -> Option<ActionDecision> {
    let (action_id, req) = match build_request(grants, input) {
        Ok(pair) => pair,
        Err(decision) => return Some(*decision),
    };
    let library_id = req.library_id.to_string();
    let root_id = req.root_id.clone();
    let relative_path = req.relative_path.clone();
    if !recheck_before_side_effect(state, plugin_id, source, inv, Some(&library_id)).await {
        return None;
    }
    let permit = ActionPermit {
        invocation: inv.clone(),
        alive: source.alive.clone(),
        plugin_id: plugin_id.to_string(),
        action_id: action_id.clone(),
        relative_path: relative_path.clone(),
    };
    let (outcome, detail) = match replace_from_action(state, req, permit).await {
        Ok(ReplaceWithStrmOutcome::Applied { .. }) => (PluginActionOutcome::Applied, None),
        Ok(ReplaceWithStrmOutcome::Duplicate { .. }) => (PluginActionOutcome::Duplicate, None),
        Err(ReplaceWithStrmError::Cancelled) => {
            tracing::debug!(
                plugin_id,
                action_id,
                library_id,
                "replace_with_strm cancelled before commit; skipping receipt"
            );
            return None;
        }
        Err(ReplaceWithStrmError::Busy(msg) | ReplaceWithStrmError::Io(msg)) => {
            tracing::warn!(
                action_id,
                library_id,
                error = %msg,
                "replace_with_strm transient failure; retrying later"
            );
            return None;
        }
        Err(err) => (PluginActionOutcome::Rejected, Some(err.to_string())),
    };
    Some(ActionDecision {
        outcome,
        detail,
        action_kind: "replace_with_strm",
        library_id: Some(library_id),
        root_id,
        relative_path: Some(relative_path),
    })
}
