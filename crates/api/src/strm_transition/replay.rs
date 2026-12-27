//! Read-side lookup and replay confirmation for in-place `.strm` transitions.
//!
//! Ensures unconfirmed (`staged` / `committed`) transitions return `Busy` instead
//! of prematurely acknowledging `Duplicate`, and re-verifies the ledger snapshot
//! after off-lock disk reads.

use std::io::Read;
use std::path::Path;

use domain::{FilePresence, FilePublication};

use super::recovery::drain_strm_fact_rewrites;
use super::{
    ReplaceWithStrmError, ReplaceWithStrmOutcome, ReplaceWithStrmRequest, map_store_error,
};
use crate::http::store_wait::store_read;
use crate::management::ApiState;

const MAX_REPLAY_CHECK_ATTEMPTS: usize = 2;

pub(super) async fn load_transition_lookup(
    state: &ApiState,
    req: &ReplaceWithStrmRequest,
) -> Result<store::library_write::StrmTransitionLookup, ReplaceWithStrmError> {
    let lib_id = req.library_id;
    let root_id = req.root_id.clone();
    let rel = req.relative_path.clone();
    store_read(state, &[store::Db::Library], move |store| {
        store.resolve_strm_transition_target(lib_id, root_id.as_deref(), &rel)
    })
    .await
    .map_err(|e| ReplaceWithStrmError::Busy(e.to_string()))?
    .map_err(map_store_error)
}

fn validate_strm_replay_lookup(
    lookup: &store::library_write::StrmTransitionLookup,
    req: &ReplaceWithStrmRequest,
) -> Result<(), ReplaceWithStrmError> {
    if lookup.file.file_id != req.expected_file_id
        || lookup.strm_from_revision != Some(req.expected_version.revision)
        || lookup.strm_from_source_version.as_deref()
            != Some(req.expected_version.source_version.as_str())
    {
        return Err(ReplaceWithStrmError::Conflict(
            "target .strm does not match expected source file identity/version".into(),
        ));
    }
    if lookup.pending_phase.is_some() {
        return Err(ReplaceWithStrmError::Busy(
            "STRM transition is awaiting confirmation".into(),
        ));
    }
    if lookup.file.publication != FilePublication::Published
        || lookup.file.presence != FilePresence::Present
    {
        return Err(ReplaceWithStrmError::Busy(
            "target .strm is not published and present".into(),
        ));
    }
    Ok(())
}

fn read_strm_url_strict(path: &Path) -> Result<Option<String>, ReplaceWithStrmError> {
    let file = std::fs::File::open(path)
        .map_err(|e| ReplaceWithStrmError::Io(format!("open target .strm failed: {e}")))?;
    let mut handle = file.take((marker::target::MAX_STRM_PARSE_BYTES + 1) as u64);
    let mut buf = Vec::new();
    handle
        .read_to_end(&mut buf)
        .map_err(|e| ReplaceWithStrmError::Io(format!("read target .strm failed: {e}")))?;
    Ok(marker::target::parse_strm_url(&buf))
}

pub(super) async fn check_duplicate_strm(
    state: &ApiState,
    initial_lookup: store::library_write::StrmTransitionLookup,
    req: &ReplaceWithStrmRequest,
) -> Result<ReplaceWithStrmOutcome, ReplaceWithStrmError> {
    let requested_playable = marker::target::parse_strm_url(req.strm_url.as_bytes());
    let mut lookup = initial_lookup;

    for _attempt in 0..MAX_REPLAY_CHECK_ATTEMPTS {
        validate_strm_replay_lookup(&lookup, req)?;

        let existing_path = lookup.file.path.clone();
        let existing_url =
            tokio::task::spawn_blocking(move || read_strm_url_strict(&existing_path))
                .await
                .map_err(|e| ReplaceWithStrmError::Io(e.to_string()))??;

        let recheck = load_transition_lookup(state, req).await?;
        if !recheck.is_strm {
            if recheck.file.file_id == req.expected_file_id
                && recheck.file.version == req.expected_version
            {
                return Err(ReplaceWithStrmError::Busy(
                    "STRM transition state changed concurrently".into(),
                ));
            }
            return Err(ReplaceWithStrmError::Conflict(
                "target changed concurrently".into(),
            ));
        }
        validate_strm_replay_lookup(&recheck, req)?;

        if recheck.file.path != lookup.file.path || recheck.file.version != lookup.file.version {
            lookup = recheck;
            continue;
        }

        let urls_match = match (existing_url.as_deref(), requested_playable.as_deref()) {
            (Some(existing), Some(requested)) => library::strm_urls_equivalent(existing, requested),
            _ => false,
        };
        if urls_match {
            let drain_state = state.clone();
            let file_id = recheck.file.file_id;
            match tokio::task::spawn_blocking(move || {
                if let Err(error) = drain_state
                    .store
                    .wake_pending_strm_fact_rewrites_for_file(file_id)
                {
                    tracing::warn!(%file_id, %error, "STRM Duplicate 重放唤醒待改写任务失败");
                }
                drain_strm_fact_rewrites(&drain_state)
            })
            .await
            {
                Ok(Ok(_)) => {}
                Ok(Err(error)) => {
                    tracing::warn!(%error, "STRM Duplicate 重放时补写 subscribe_facts 未完成");
                }
                Err(error) => {
                    tracing::warn!(%error, "STRM Duplicate 重放时补写 subscribe_facts 任务中断");
                }
            }
            return Ok(ReplaceWithStrmOutcome::Duplicate {
                file_id: recheck.file.file_id,
            });
        }
        return Err(ReplaceWithStrmError::Conflict(
            "target is already a .strm file with a different URL".into(),
        ));
    }

    Err(ReplaceWithStrmError::Busy(
        "target .strm changed during replay verification".into(),
    ))
}

pub(super) async fn recheck_registration(
    state: &ApiState,
    req: &ReplaceWithStrmRequest,
    original: ReplaceWithStrmError,
) -> Result<ReplaceWithStrmOutcome, ReplaceWithStrmError> {
    let lookup = load_transition_lookup(state, req).await?;
    if lookup.is_strm {
        return check_duplicate_strm(state, lookup, req).await;
    }
    if lookup.file.file_id == req.expected_file_id
        && lookup.file.version == req.expected_version
        && lookup.pending_phase.is_some()
    {
        return Err(ReplaceWithStrmError::Busy(
            "STRM transition is awaiting confirmation".into(),
        ));
    }
    Err(original)
}
