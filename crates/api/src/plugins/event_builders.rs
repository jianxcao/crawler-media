use std::path::Path;

use domain::{LedgerId, LibraryId, MediaId, SiteId, SubscribeId};
use plugin_api::{DownloadAfterEvent, SiteCheckinAfterEvent, TransferCompletedEvent};
use store::plugin_events::EmitOutboxEventInput;
use store::{DownloadOperationRecord, DownloadOperationState, Store};
use uuid::Uuid;

#[derive(Clone, Debug)]
pub(crate) struct TransferSource {
    pub file_id: LedgerId,
    pub file_revision: i64,
    pub source_version: String,
    pub root_id: String,
}

/// Strip `full_path` strictly against the single root path that published it.
/// Returns `None` if the path escapes `root_path` or resolves to an empty relative path.
pub(crate) fn strip_single_root_rel(root_path: &Path, full_path: &Path) -> Option<String> {
    let text = match full_path.strip_prefix(root_path) {
        Ok(rel) => rel.to_string_lossy().into_owned(),
        Err(_) => {
            let canon_root = std::fs::canonicalize(root_path).ok()?;
            let canon_dest = std::fs::canonicalize(full_path).ok()?;
            canon_dest
                .strip_prefix(&canon_root)
                .ok()?
                .to_string_lossy()
                .into_owned()
        }
    };
    (!text.is_empty()).then_some(text)
}

/// Look up an enabled root belonging to `library_id` and strip `full_path` against it.
pub(crate) fn resolve_root_relative_path(
    store: &Store,
    library_id: LibraryId,
    root_id: &str,
    full_path: &Path,
) -> Option<String> {
    let lib_str = library_id.to_string();
    let root = store
        .list_library_roots()
        .ok()?
        .into_iter()
        .find(|r| r.enabled && r.library_id == lib_str && r.id == root_id)?;
    strip_single_root_rel(&root.path, full_path)
}

pub(crate) fn build_site_checkin_after_event(
    site_id: SiteId,
    window_key: &str,
    outcome_state: &str,
    now_ms: i64,
) -> Option<EmitOutboxEventInput> {
    let site_str = site_id.to_string();
    let payload = SiteCheckinAfterEvent {
        site_id: site_str.clone(),
        action: "checkin".to_string(),
        state: outcome_state.to_string(),
        window_key: window_key.to_string(),
    };
    let payload_json = serde_json::to_string(&payload).ok()?;
    let handles_json = serde_json::to_string(&[&site_str]).ok()?;
    Some(EmitOutboxEventInput {
        event_id: format!(
            "evt-checkin-{site_str}-{window_key}-{}",
            Uuid::new_v4().simple()
        ),
        schema_version: 1,
        event_domain: "site".to_string(),
        event_kind: "site.checkin.after".to_string(),
        entity_type: "site".to_string(),
        entity_id: site_str.clone(),
        entity_sequence: None,
        entity_revision: 1,
        cause_id: format!("checkin:{site_str}:{window_key}"),
        subject: "system".to_string(),
        site_id: Some(site_str),
        subscribe_id: None,
        library_id: None,
        handles_json,
        payload_json,
        occurred_at: now_ms.max(0),
        created_at: now_ms.max(0),
    })
}

pub(crate) fn build_download_after_event(
    op: &DownloadOperationRecord,
    resolved_state: DownloadOperationState,
    info_hash: Option<&str>,
    verified_total_bytes: Option<i64>,
    now_ms: i64,
) -> Option<EmitOutboxEventInput> {
    let outcome = match resolved_state {
        DownloadOperationState::Submitted => "submitted",
        DownloadOperationState::Rejected => "rejected",
        DownloadOperationState::Unknown => "unknown",
        DownloadOperationState::Failed => "failed",
        _ => return None,
    };
    let payload = DownloadAfterEvent {
        operation_id: op.operation_id.clone(),
        downloader_id: op.downloader_id.map(|id| id.to_string()),
        info_hash: info_hash
            .map(str::to_string)
            .or_else(|| op.info_hash.clone()),
        outcome: outcome.to_string(),
        verified_total_bytes: verified_total_bytes.and_then(|v| u64::try_from(v).ok()),
    };
    let payload_json = serde_json::to_string(&payload).ok()?;
    let handles_json = serde_json::to_string(&[&op.operation_id]).ok()?;
    Some(EmitOutboxEventInput {
        event_id: format!("evt-dl-{}-{}", op.operation_id, Uuid::new_v4().simple()),
        schema_version: 1,
        event_domain: "download".to_string(),
        event_kind: "download.after".to_string(),
        entity_type: "download_operation".to_string(),
        entity_id: op.operation_id.clone(),
        entity_sequence: None,
        entity_revision: op.revision.saturating_add(1).max(1),
        cause_id: format!("download:{}", op.operation_id),
        subject: "system".to_string(),
        site_id: op
            .site_id
            .filter(|id| !id.as_uuid().is_nil())
            .map(|id| id.to_string()),
        subscribe_id: op.subscribe_id.map(|id| id.to_string()),
        library_id: None,
        handles_json,
        payload_json,
        occurred_at: now_ms.max(0),
        created_at: now_ms.max(0),
    })
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_transfer_completed_event(
    media_id: MediaId,
    library_id: LibraryId,
    subscribe_id: Option<SubscribeId>,
    source: TransferSource,
    relative_path: String,
    file_count: u64,
    total_bytes: u64,
    cause_id: String,
    now_ms: i64,
) -> Option<EmitOutboxEventInput> {
    let media_str = media_id.to_string();
    let lib_str = library_id.to_string();
    let payload = TransferCompletedEvent {
        media_id: media_str.clone(),
        library_id: lib_str.clone(),
        relative_path: relative_path.clone(),
        file_count: u32::try_from(file_count).unwrap_or(u32::MAX),
        total_bytes,
    };
    let mut payload_val = serde_json::to_value(&payload).ok()?;
    if let Some(obj) = payload_val.as_object_mut() {
        obj.insert(
            "file_id".into(),
            serde_json::Value::String(source.file_id.to_string()),
        );
        obj.insert(
            "file_revision".into(),
            serde_json::Value::Number(source.file_revision.into()),
        );
        obj.insert(
            "source_version".into(),
            serde_json::Value::String(source.source_version),
        );
        obj.insert("root_id".into(), serde_json::Value::String(source.root_id));
        obj.insert(
            "is_strm".into(),
            serde_json::Value::Bool(relative_path.to_ascii_lowercase().ends_with(".strm")),
        );
    }
    let payload_json = serde_json::to_string(&payload_val).ok()?;
    let handles_json = serde_json::to_string(&[&media_str]).ok()?;
    let cause = if cause_id.trim().is_empty() {
        format!("transfer:{media_str}")
    } else {
        cause_id
    };
    Some(EmitOutboxEventInput {
        event_id: format!("evt-transfer-{media_str}-{}", Uuid::new_v4().simple()),
        schema_version: 1,
        event_domain: "transfer".to_string(),
        event_kind: "transfer.completed".to_string(),
        entity_type: "media".to_string(),
        entity_id: media_str,
        entity_sequence: None,
        entity_revision: 1,
        cause_id: cause,
        subject: "system".to_string(),
        site_id: None,
        subscribe_id: subscribe_id.map(|id| id.to_string()),
        library_id: Some(lib_str),
        handles_json,
        payload_json,
        occurred_at: now_ms.max(0),
        created_at: now_ms.max(0),
    })
}
