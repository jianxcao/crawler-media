use std::collections::HashSet;

use domain::SubscribeId;

#[derive(Clone, Debug)]
pub(crate) struct TaskDeletionSnapshot {
    pub(crate) downloader_id: domain::DownloaderId,
    pub(crate) norm_hash: Option<String>,
    pub(crate) owned_records: Vec<store::DownloadOwnershipRecord>,
    pub(crate) piggybacked_ops: Vec<store::DownloadOperationRecord>,
    pub(crate) boost_facts: Vec<crate::download_service::task_delete_boost::StagedBoostFactRef>,
}

impl TaskDeletionSnapshot {
    pub(crate) fn retain_operations(
        &mut self,
        mut keep: impl FnMut(&str, Option<&str>, Option<&str>) -> bool,
    ) {
        self.owned_records.retain(|row| {
            keep(
                &row.operation_id,
                row.session_id.as_deref(),
                row.task_instance_id.as_deref(),
            )
        });
        self.piggybacked_ops.retain(|row| {
            keep(
                &row.operation_id,
                row.session_id.as_deref(),
                row.task_instance_id.as_deref(),
            )
        });
    }

    pub(crate) fn ownership_tags(&self) -> HashSet<&str> {
        self.ownership_tags_matching(|_| true)
    }

    pub(crate) fn ownership_tags_matching(
        &self,
        mut matches: impl FnMut(&str) -> bool,
    ) -> HashSet<&str> {
        self.owned_records
            .iter()
            .map(|row| (row.operation_id.as_str(), row.ownership_tag.as_str()))
            .chain(
                self.piggybacked_ops
                    .iter()
                    .map(|op| (op.operation_id.as_str(), op.ownership_tag.as_str())),
            )
            .filter_map(|(operation, tag)| matches(operation).then_some(tag))
            .collect()
    }
}

/// Capture pre-delete ownership rows, piggybacked `Submitted` operations without an
/// ownership row, for this exact endpoint in a short pre-RPC read snapshot.
/// Boost facts are added later, after verifying the targeted remote effect.
pub(crate) fn capture_task_deletion_snapshot(
    store: &crate::Store,
    dl_id: domain::DownloaderId,
    hash: Option<&str>,
    endpoint: Option<&str>,
    subscribe_enclosures: &[(SubscribeId, &str)],
) -> Result<TaskDeletionSnapshot, String> {
    let norm_hash = hash
        .map(|h| h.trim().to_ascii_lowercase())
        .filter(|h| !h.is_empty());
    let (owned_records, piggybacked_ops) = store
        .with_read_snapshot(
            &[store::Db::Subscribe],
            crate::http::store_wait::STORE_READ_WAIT,
            || {
                let mut seen_tags: HashSet<String> = HashSet::new();
                let mut owned_records = Vec::new();
                if let Some(h) = norm_hash.as_deref() {
                    for own in store.find_download_ownership_by_hash(dl_id, h)? {
                        if own.ownership_state == store::DownloadOwnershipState::Owned
                            && own.endpoint_fingerprint.as_deref() == endpoint
                            && seen_tags.insert(own.ownership_tag.clone())
                        {
                            owned_records.push(own);
                        }
                    }
                }
                for (sid, enc) in subscribe_enclosures {
                    for own in store.owned_for_enclosure(dl_id, *sid, enc)? {
                        if own.endpoint_fingerprint.as_deref() == endpoint
                            && seen_tags.insert(own.ownership_tag.clone())
                        {
                            owned_records.push(own);
                        }
                    }
                }
                let mut piggybacked_ops = Vec::new();
                if let Some(h) = norm_hash.as_deref() {
                    let mut seen_op_tags: HashSet<String> = HashSet::new();
                    for op in store.submitted_without_ownership_for_hash(dl_id, h)? {
                        if op.endpoint_fingerprint.as_deref() == endpoint
                            && !seen_tags.contains(&op.ownership_tag)
                            && seen_op_tags.insert(op.ownership_tag.clone())
                        {
                            piggybacked_ops.push(op);
                        }
                    }
                }
                Ok::<_, store::StoreError>((owned_records, piggybacked_ops))
            },
        )
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())?;
    Ok(TaskDeletionSnapshot {
        downloader_id: dl_id,
        norm_hash,
        owned_records,
        piggybacked_ops,
        boost_facts: Vec::new(),
    })
}

/// A read-only absence can settle a previously staged Boost intent on this
/// exact connection, but must not stage an unrelated same-hash fact or retry
/// deletion. Finalization checks the old fact revision and persisted file proof.
pub(crate) fn capture_absent_boost_intents(
    store: &crate::Store,
    downloader_id: domain::DownloaderId,
    hash: &str,
    endpoint: Option<&str>,
    scoped_tags: Option<&HashSet<&str>>,
) -> Result<Vec<crate::download_service::task_delete_boost::StagedBoostFactRef>, String> {
    use crate::download_service::task_delete_boost::{StagedBoostFactRef, parse_delete_intent};

    let Some(endpoint) = endpoint else {
        return Ok(Vec::new());
    };
    if scoped_tags.is_some_and(HashSet::is_empty) {
        return Ok(Vec::new());
    }
    let hash = hash.trim();
    let facts = store
        .list_unsettled_boost_deletes_for_hash(downloader_id, hash)
        .map_err(|error| error.to_string())?;
    Ok(facts
        .into_iter()
        .filter_map(|fact| {
            let (_, intent) = parse_delete_intent(&fact)?;
            let current = match fact.state {
                store::BoostTaskState::RetainedOnly => {
                    intent.status == "awaiting_file_removal" && intent.delete_files
                }
                _ => intent.status == "pending",
            };
            (current
                && intent.endpoint_fingerprint.as_deref() == Some(endpoint)
                && intent.ownership_tag == fact.ownership_tag
                && intent.info_hash.eq_ignore_ascii_case(hash)
                && scoped_tags.is_none_or(|tags| tags.contains(fact.ownership_tag.as_str())))
            .then_some(StagedBoostFactRef {
                task_fact_id: fact.task_fact_id,
                revision: fact.revision,
                staged_live_delete_files: None,
            })
        })
        .collect())
}

/// Settle ONLY the records captured in `snapshot` using revision CAS and atomic
/// unowned checks. Concurrent re-submissions or revision bumps are preserved intact.
pub(crate) fn finalize_deleted_task_from_snapshot(
    store: &crate::Store,
    snapshot: &TaskDeletionSnapshot,
    delete_files: bool,
    now_utc: i64,
) -> Result<(), String> {
    use store::StoreError;
    use store::plugins::PluginError;

    for own in &snapshot.owned_records {
        let res = store.compare_and_record_download_ownership(
            own.revision,
            &store::RecordDownloadOwnershipInput {
                downloader_id: snapshot.downloader_id,
                ownership_tag: own.ownership_tag.clone(),
                info_hash: own.info_hash.clone().or_else(|| snapshot.norm_hash.clone()),
                operation_id: own.operation_id.clone(),
                subscribe_id: own.subscribe_id,
                plugin_id: own.plugin_id.clone(),
                subject: own.subject.clone(),
                site_id: own.site_id,
                enclosure: own.enclosure.clone(),
                ownership_state: store::DownloadOwnershipState::Deleted,
                provenance_kind: own.provenance_kind,
                verified_bytes: own.verified_bytes,
                bytes_digest: own.bytes_digest.clone(),
                endpoint_fingerprint: own.endpoint_fingerprint.clone(),
                session_id: own.session_id.clone(),
                task_instance_id: own.task_instance_id.clone(),
                fresh_creation_proof: None,
                now_utc,
            },
        );
        match res {
            Ok(_) | Err(StoreError::Plugin(PluginError::Conflict | PluginError::NotFound)) => {}
            Err(error) => return Err(error.to_string()),
        }
    }
    if let Some(norm_hash) = snapshot.norm_hash.as_deref() {
        for op in &snapshot.piggybacked_ops {
            let res = store.tombstone_piggybacked_operation_if_unowned(
                op.revision,
                norm_hash,
                &store::RecordDownloadOwnershipInput {
                    downloader_id: snapshot.downloader_id,
                    ownership_tag: op.ownership_tag.clone(),
                    info_hash: Some(norm_hash.to_string()),
                    operation_id: op.operation_id.clone(),
                    subscribe_id: op.subscribe_id,
                    plugin_id: op.plugin_id.clone(),
                    subject: op.subject.clone(),
                    site_id: op.site_id,
                    enclosure: op.enclosure.clone(),
                    ownership_state: store::DownloadOwnershipState::Deleted,
                    provenance_kind: store::DownloadProvenanceKind::ExistingOwned,
                    verified_bytes: op.verified_bytes,
                    bytes_digest: op.bytes_digest.clone(),
                    endpoint_fingerprint: op.endpoint_fingerprint.clone(),
                    session_id: op.session_id.clone(),
                    task_instance_id: op.task_instance_id.clone(),
                    fresh_creation_proof: None,
                    now_utc,
                },
            );
            match res {
                Ok(_) | Err(StoreError::Plugin(PluginError::Conflict | PluginError::NotFound)) => {}
                Err(error) => return Err(error.to_string()),
            }
        }
    }
    crate::download_service::task_delete_boost::finalize_boost_task_facts_from_snapshot(
        store,
        &snapshot.boost_facts,
        delete_files,
        now_utc,
    )
}
