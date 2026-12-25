//! Durable, in-process pending fixture for ordinary task-action tests.
use domain::{DownloaderId, SubscribeId};
use store::{
    AcceptDownloadOperationInput, DownloadOperationState, PendingDownload, ReplayedPendingInput,
    ReplayedPendingOutcome, Store, TransitionDownloadOperationInput,
};

pub fn seed_confirmed_action(
    store: &Store,
    id: SubscribeId,
    pending: &PendingDownload,
    submitted_at: i64,
) -> String {
    // With no configured instance, the injected default client still has
    // the nil logical route. Persist it on both sides of the confirmation.
    let pending = PendingDownload {
        downloader_id: Some(
            pending
                .downloader_id
                .unwrap_or_else(|| DownloaderId::from_uuid(uuid::Uuid::nil())),
        ),
        ..pending.clone()
    };
    let operation_id = uuid::Uuid::new_v4().to_string();
    let input = AcceptDownloadOperationInput {
        operation_id: operation_id.clone(),
        idempotency_key: operation_id.clone(),
        source_kind: "subscribe".into(),
        subscribe_id: Some(id),
        plugin_id: None,
        subject: id.to_string(),
        cause_id: "fixture".into(),
        site_id: Some(pending.torrent.site_id),
        downloader_id: pending.downloader_id,
        endpoint_fingerprint: None,
        enclosure: pending.torrent.enclosure.clone(),
        ownership_tag: format!("cm-op:{operation_id}"),
        info_hash: None,
        bytes_digest: None,
        verified_bytes: None,
        request_digest: "fixture".into(),
        now_utc: 1,
    };
    let operation = store.accept_download_operation(&input).unwrap().operation;
    let mut transition = TransitionDownloadOperationInput {
        operation_id: operation_id.clone(),
        expected_revision: operation.revision,
        next_state: DownloadOperationState::Submitting,
        downloader_id: None,
        endpoint_fingerprint: None,
        session_id: None,
        task_instance_id: None,
        submit_tags: None,
        requested_paused: None,
        info_hash: None,
        bytes_digest: None,
        verified_bytes: None,
        outcome_code: None,
        error_message: None,
        submitted_at: None,
        now_utc: 2,
    };
    let operation = store.transition_download_operation(&transition).unwrap();
    transition.expected_revision = operation.revision;
    transition.next_state = DownloadOperationState::Submitted;
    transition.submitted_at = Some(submitted_at);
    transition.now_utc = submitted_at;
    store.transition_download_operation(&transition).unwrap();
    assert_eq!(
        store
            .ensure_replayed_pending_submission(&ReplayedPendingInput {
                subscribe_id: id,
                score: 80,
                pending: &pending,
                info_hash: None,
                operation_id: Some(&operation_id),
                is_unknown: false,
                submitted_at,
            })
            .unwrap(),
        ReplayedPendingOutcome::Inserted
    );
    format!("pending:{id}:{operation_id}")
}
