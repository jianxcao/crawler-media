//! Round 27 Task 3 store tests: scoped deletion snapshot queries, hash
//! normalization on operation writers, and full-index EXPLAIN QUERY PLAN checks.

use domain::{DownloaderId, SubscribeId};
use store::download_operations::*;
use store::{Db, Store};

#[allow(clippy::too_many_arguments)]
fn seed_op(
    store: &Store,
    dl_id: DownloaderId,
    sub_id: Option<SubscribeId>,
    op_id: &str,
    tag: &str,
    hash: Option<&str>,
    enc: &str,
    now_utc: i64,
) -> DownloadOperationRecord {
    let acc = store
        .accept_download_operation(&AcceptDownloadOperationInput {
            operation_id: op_id.into(),
            idempotency_key: format!("ik-{op_id}"),
            source_kind: "manual".into(),
            subscribe_id: sub_id,
            plugin_id: None,
            subject: "user:test".into(),
            cause_id: "r27-s3".into(),
            site_id: None,
            downloader_id: Some(dl_id),
            endpoint_fingerprint: None,
            enclosure: enc.into(),
            ownership_tag: tag.into(),
            info_hash: hash.map(str::to_string),
            bytes_digest: Some(format!("dig-{op_id}")),
            verified_bytes: Some(1024),
            request_digest: format!("req-{op_id}"),
            now_utc,
        })
        .unwrap();
    let sub = store
        .transition_download_operation(&TransitionDownloadOperationInput {
            operation_id: op_id.into(),
            expected_revision: acc.operation.revision,
            next_state: DownloadOperationState::Submitting,
            downloader_id: Some(dl_id),
            endpoint_fingerprint: None,
            session_id: None,
            task_instance_id: None,
            submit_tags: None,
            requested_paused: None,
            info_hash: hash.map(str::to_string),
            bytes_digest: Some(format!("dig-{op_id}")),
            verified_bytes: Some(1024),
            outcome_code: None,
            error_message: None,
            submitted_at: None,
            now_utc: now_utc + 1,
        })
        .unwrap();
    store
        .transition_download_operation(&TransitionDownloadOperationInput {
            operation_id: op_id.into(),
            expected_revision: sub.revision,
            next_state: DownloadOperationState::Submitted,
            downloader_id: Some(dl_id),
            endpoint_fingerprint: None,
            session_id: None,
            task_instance_id: None,
            submit_tags: None,
            requested_paused: None,
            info_hash: hash.map(str::to_string),
            bytes_digest: Some(format!("dig-{op_id}")),
            verified_bytes: Some(1024),
            outcome_code: Some("submitted".into()),
            error_message: None,
            submitted_at: Some(now_utc + 2),
            now_utc: now_utc + 2,
        })
        .unwrap()
}

#[test]
fn round27_scoped_snapshot_queries_and_hash_normalization() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let store = Store::open(dir.path()).unwrap();
    let dl_a = DownloaderId::new();
    let sub_a = SubscribeId::new();
    let enc_a = "http://127.0.0.1/enc-only.torrent";

    // Retired op on target hash must be excluded.
    seed_op(
        &store,
        dl_a,
        None,
        "op-ret",
        "tag-ret",
        Some("  AABBCC11  "),
        "http://127.0.0.1/ret.torrent",
        1_700_000_000,
    );
    store
        .retire_deleted_downloader_records(dl_a, 1_700_000_005)
        .unwrap();

    // Mixed-case + padded info_hash is normalized across accept/transition/reconcile.
    let op_owned = seed_op(
        &store,
        dl_a,
        Some(sub_a),
        "op-owned",
        "tag-owned",
        Some("  AABBCC11  "),
        "http://127.0.0.1/owned.torrent",
        1_700_000_010,
    );
    assert_eq!(op_owned.info_hash.as_deref(), Some("aabbcc11"));
    store
        .record_download_ownership(&RecordDownloadOwnershipInput {
            downloader_id: dl_a,
            ownership_tag: "tag-owned".into(),
            info_hash: Some("AABBCC11".into()),
            operation_id: "op-owned".into(),
            subscribe_id: Some(sub_a),
            plugin_id: None,
            subject: "user:test".into(),
            site_id: None,
            enclosure: "http://127.0.0.1/owned.torrent".into(),
            ownership_state: DownloadOwnershipState::Owned,
            provenance_kind: DownloadProvenanceKind::CreatedFresh,
            verified_bytes: Some(1024),
            bytes_digest: Some("dig-op-owned".into()),
            endpoint_fingerprint: None,
            session_id: None,
            task_instance_id: None,
            fresh_creation_proof: None,
            now_utc: 1_700_000_015,
        })
        .unwrap();

    // Two unowned Submitted ops on same hash (ordered updated_at DESC, operation_id ASC).
    seed_op(
        &store,
        dl_a,
        None,
        "op-unowned-old",
        "tag-unowned-1",
        Some("aabbcc11"),
        "http://127.0.0.1/u1.torrent",
        1_700_000_020,
    );
    seed_op(
        &store,
        dl_a,
        None,
        "op-unowned-new",
        "tag-unowned-2",
        Some("  AABBCC11 "),
        "http://127.0.0.1/u2.torrent",
        1_700_000_030,
    );

    // Enclosure-only Owned row (info_hash = None) + Deleted row on same enclosure.
    seed_op(
        &store,
        dl_a,
        Some(sub_a),
        "op-enc-owned",
        "tag-enc-owned",
        None,
        enc_a,
        1_700_000_040,
    );
    seed_op(
        &store,
        dl_a,
        Some(sub_a),
        "op-enc-del",
        "tag-enc-del",
        None,
        enc_a,
        1_700_000_045,
    );
    for (op_id, tag, state) in [
        (
            "op-enc-owned",
            "tag-enc-owned",
            DownloadOwnershipState::Owned,
        ),
        ("op-enc-del", "tag-enc-del", DownloadOwnershipState::Deleted),
    ] {
        store
            .record_download_ownership(&RecordDownloadOwnershipInput {
                downloader_id: dl_a,
                ownership_tag: tag.into(),
                info_hash: None,
                operation_id: op_id.into(),
                subscribe_id: Some(sub_a),
                plugin_id: None,
                subject: "user:test".into(),
                site_id: None,
                enclosure: enc_a.into(),
                ownership_state: state,
                provenance_kind: DownloadProvenanceKind::CreatedFresh,
                verified_bytes: Some(1024),
                bytes_digest: Some(format!("dig-{op_id}")),
                endpoint_fingerprint: None,
                session_id: None,
                task_instance_id: None,
                fresh_creation_proof: None,
                now_utc: 1_700_000_050,
            })
            .unwrap();
    }

    let piggy = store
        .submitted_without_ownership_for_hash(dl_a, "  AaBbCc11 ")
        .unwrap();
    let piggy_ids: Vec<&str> = piggy.iter().map(|op| op.operation_id.as_str()).collect();
    assert_eq!(piggy_ids, vec!["op-unowned-new", "op-unowned-old"]);

    let enc_rows = store.owned_for_enclosure(dl_a, sub_a, enc_a).unwrap();
    assert_eq!(enc_rows.len(), 1);
    assert_eq!(enc_rows[0].ownership_tag, "tag-enc-owned");

    let by_hash = store
        .find_download_ownership_by_hash(dl_a, " AABBCC11 ")
        .unwrap();
    assert_eq!(by_hash.len(), 1);
    assert_eq!(by_hash[0].ownership_tag, "tag-owned");

    // Verify EXPLAIN QUERY PLAN uses full index keys with no table scans.
    let plans = store
        .with_read(Db::Subscribe, |conn| {
            let eqp = |sql: &str, params: &[&str]| -> rusqlite::Result<String> {
                let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
                let rows: Vec<String> = stmt
                    .query_map(rusqlite::params_from_iter(params.iter()), |r| {
                        r.get::<_, String>(3)
                    })?
                    .collect::<Result<_, _>>()?;
                Ok(rows.join(" | "))
            };
            let dl_s = dl_a.to_string();
            let sub_s = sub_a.to_string();
            let p_own_hash = eqp(
                "SELECT ownership_tag FROM download_ownership WHERE downloader_id = ?1 AND info_hash = ?2",
                &[&dl_s, "aabbcc11"],
            )?;
            let p_sub_enc = eqp(
                "SELECT ownership_tag FROM download_ownership
                 WHERE downloader_id = ?1 AND subscribe_id = ?2 AND enclosure = ?3 AND ownership_state = 'owned'
                 ORDER BY updated_at DESC, ownership_tag ASC",
                &[&dl_s, &sub_s, enc_a],
            )?;
            let p_piggy = eqp(
                "SELECT op.operation_id FROM download_operations op
                 WHERE op.downloader_id = ?1 AND op.info_hash = ?2 AND op.state = 'submitted' AND op.downloader_retired_at IS NULL
                   AND NOT EXISTS (SELECT 1 FROM download_ownership o WHERE o.downloader_id = op.downloader_id AND o.ownership_tag = op.ownership_tag)
                 ORDER BY op.updated_at DESC, op.operation_id ASC",
                &[&dl_s, "aabbcc11"],
            )?;
            Ok((p_own_hash, p_sub_enc, p_piggy))
        })
        .unwrap();
    assert!(
        plans
            .0
            .contains("download_ownership_hash_idx (downloader_id=? AND info_hash=?)"),
        "expected 2-column hash index seek, got: {}",
        plans.0
    );
    assert!(
        plans.1.contains("download_ownership_sub_enclosure_idx (downloader_id=? AND subscribe_id=? AND enclosure=?)")
            && !plans.1.contains("USE TEMP B-TREE"),
        "expected 3-column enclosure index seek without temp sort, got: {}",
        plans.1
    );
    assert!(
        plans
            .2
            .contains("download_operations_submitted_hash_idx (downloader_id=? AND info_hash=?)")
            && !plans.2.contains("USE TEMP B-TREE"),
        "expected partial submitted hash index seek without temp sort, got: {}",
        plans.2
    );
}
