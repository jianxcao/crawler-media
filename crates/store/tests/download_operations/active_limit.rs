use std::sync::{Arc, Barrier};

use domain::DownloaderId;
use store::download_operations::*;
use store::plugins::PluginError;
use store::{Store, StoreError};

use super::accept_input;

fn seed_provisional(store: &Store, dl_id: DownloaderId, tag: &str, now: i64) -> i64 {
    let op_id = format!("op-{tag}");
    store
        .accept_download_operation(&accept_input(
            &op_id,
            &format!("ik-{tag}"),
            None,
            Some(dl_id),
        ))
        .unwrap();
    store
        .reserve_boost_provisional(&ReserveBoostProvisionalInput {
            reservation_id: format!("res-{tag}"),
            operation_id: op_id,
            quota_key: format!("builtin.boost:{dl_id}"),
            plugin_id: "builtin.boost".into(),
            site_id: None,
            downloader_id: dl_id,
            info_hash: Some(format!("hash-{tag}")),
            estimated_bytes: 2048,
            expires_at: None,
            now_utc: now,
        })
        .unwrap()
        .revision
}

fn commit_final(
    store: &Store,
    tag: &str,
    rev: i64,
    budget_bytes: i64,
    max_active: Option<i64>,
    now: i64,
) -> Result<BoostReservationRecord, StoreError> {
    store.commit_boost_final_reservation(&CommitBoostFinalInput {
        operation_id: format!("op-{tag}"),
        expected_reservation_revision: rev,
        info_hash: format!("hash-{tag}"),
        bytes_digest: format!("dig-{tag}"),
        verified_bytes: 2048,
        budget_bytes,
        max_add_per_hour: None,
        max_active,
        endpoint_fingerprint: None,
        submit_tags: None,
        requested_paused: None,
        mark_operation_submitting: true,
        now_utc: now,
    })
}

fn active_task_fact(dl_id: DownloaderId, tag: &str, now: i64) -> UpsertBoostTaskFactInput {
    UpsertBoostTaskFactInput {
        task_fact_id: format!("tf-{tag}"),
        plugin_id: "builtin.boost".into(),
        quota_key: format!("builtin.boost:{dl_id}"),
        downloader_id: dl_id,
        ownership_tag: format!("cm-op:op-{tag}"),
        info_hash: format!("hash-{tag}"),
        site_id: None,
        state: BoostTaskState::Downloading,
        occupied_bytes: 2048,
        retained_bytes: 0,
        hr_active: Some(false),
        hr_until: None,
        hold_until: None,
        free_until: None,
        protection_state: BoostProtectionState::Eligible,
        protection_reason: None,
        observed_at: now,
        expected_revision: None,
        now_utc: now,
    }
}

#[test]
fn round28_boost_active_limit_serializes_final_reservations() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let store = Arc::new(Store::open(dir.path()).unwrap());
    let dl_id = DownloaderId::new();
    let revs = [
        seed_provisional(&store, dl_id, "act-1", 100),
        seed_provisional(&store, dl_id, "act-2", 100),
    ];

    let barrier = Arc::new(Barrier::new(2));
    let mut handles = Vec::new();
    for (idx, rev) in revs.into_iter().enumerate() {
        let store = Arc::clone(&store);
        let barrier = Arc::clone(&barrier);
        let tag = format!("act-{}", idx + 1);
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            commit_final(&store, &tag, rev, 100_000, Some(1), 200)
        }));
    }

    let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    let ok_count = results.iter().filter(|r| r.is_ok()).count();
    let quota_err_count = results
        .iter()
        .filter(|r| matches!(r, Err(StoreError::Plugin(PluginError::QuotaExceeded))))
        .count();
    assert_eq!(ok_count, 1, "results={results:?}");
    assert_eq!(quota_err_count, 1, "results={results:?}");

    // Different downloader is isolated from dl_id's active slot.
    let dl_other = DownloaderId::new();
    let rev_other = seed_provisional(&store, dl_other, "other-dl", 210);
    commit_final(&store, "other-dl", rev_other, 100_000, Some(1), 215)
        .expect("different downloader must not be blocked");
}

#[test]
fn round28_boost_active_limit_controls_reconciled_released_and_retained() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let store = Store::open(dir.path()).unwrap();
    let dl_id = DownloaderId::new();

    // 1. Reconcile r1 to Submitted + downloading task fact; seed extra provisional (must not count).
    let rev1 = seed_provisional(&store, dl_id, "r1", 100);
    commit_final(&store, "r1", rev1, 100_000, Some(1), 110).unwrap();
    let op1 = store.get_download_operation("op-r1").unwrap().unwrap();
    store
        .reconcile_download_operation(&ReconcileDownloadOperationInput {
            operation_id: "op-r1".into(),
            expected_revision: op1.revision,
            resolved_state: DownloadOperationState::Submitted,
            info_hash: Some("hash-r1".into()),
            session_id: None,
            task_instance_id: None,
            outcome_code: None,
            error_message: None,
            ownership: Some(RecordDownloadOwnershipInput {
                downloader_id: dl_id,
                ownership_tag: "cm-op:op-r1".into(),
                info_hash: Some("hash-r1".into()),
                operation_id: "op-r1".into(),
                subscribe_id: None,
                plugin_id: Some("builtin.boost".into()),
                subject: "builtin.boost".into(),
                site_id: None,
                enclosure: "https://pt.example/op-r1.torrent".into(),
                ownership_state: DownloadOwnershipState::Owned,
                provenance_kind: DownloadProvenanceKind::CreatedFresh,
                verified_bytes: Some(2048),
                bytes_digest: Some("dig-r1".into()),
                endpoint_fingerprint: None,
                session_id: None,
                task_instance_id: None,
                fresh_creation_proof: None,
                now_utc: 120,
            }),
            boost_task_fact: Some(active_task_fact(dl_id, "r1", 120)),
            settle_subscribe_pending: false,
            now_utc: 120,
        })
        .unwrap();
    let _rev_prov = seed_provisional(&store, dl_id, "prov", 125);

    // 2. Committed r1 + active task fact occupies 1 slot (not 2): max_active=1 blocks r2, max_active=2 allows r2.
    let rev2 = seed_provisional(&store, dl_id, "r2", 130);
    assert!(matches!(
        commit_final(&store, "r2", rev2, 100_000, Some(1), 135),
        Err(StoreError::Plugin(PluginError::QuotaExceeded))
    ));
    commit_final(&store, "r2", rev2, 100_000, Some(2), 136)
        .expect("committed reservation must not double-count active task");

    // 3. Move r1 to retained_only (bytes still count, active slot freed) and confirm r2 failed (Released).
    let tf1 = store.get_boost_task_fact("tf-r1").unwrap().unwrap();
    store
        .mark_boost_task_retained_with_paths("tf-r1", tf1.revision, 2048, None, 140)
        .unwrap();
    let op2 = store.get_download_operation("op-r2").unwrap().unwrap();
    store
        .reconcile_download_operation(&ReconcileDownloadOperationInput {
            operation_id: "op-r2".into(),
            expected_revision: op2.revision,
            resolved_state: DownloadOperationState::Failed,
            info_hash: Some("hash-r2".into()),
            session_id: None,
            task_instance_id: None,
            outcome_code: Some("confirmed_failed".into()),
            error_message: Some("confirmed absent".into()),
            ownership: None,
            boost_task_fact: None,
            settle_subscribe_pending: false,
            now_utc: 145,
        })
        .unwrap();

    // 4. r3 still hits byte budget (2048 retained + 2048 > 3000), but succeeds with enough budget at max_active=1.
    let rev3 = seed_provisional(&store, dl_id, "r3", 150);
    assert!(matches!(
        commit_final(&store, "r3", rev3, 3_000, Some(1), 151),
        Err(StoreError::Plugin(PluginError::QuotaExceeded))
    ));
    commit_final(&store, "r3", rev3, 100_000, Some(1), 152)
        .expect("retained_only and released reservations must not occupy active slots");
}
