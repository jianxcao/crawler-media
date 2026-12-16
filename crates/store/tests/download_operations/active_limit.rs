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
    let reservation = store
        .get_boost_reservation_by_operation(&format!("op-{tag}"))
        .unwrap()
        .unwrap();
    store.commit_boost_final_reservation(&CommitBoostFinalInput {
        operation_id: format!("op-{tag}"),
        expected_reservation_revision: rev,
        info_hash: format!("hash-{tag}"),
        bytes_digest: format!("dig-{tag}"),
        verified_bytes: 2048,
        disk_headroom_bytes: u64::MAX,
        disk_observation: store.observe_boost_disk(reservation.downloader_id).unwrap(),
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

fn reserve_for_plugin(
    store: &Store,
    dl_id: DownloaderId,
    plugin: &str,
    estimate: i64,
) -> CommitBoostFinalInput {
    let disk_observation = store.observe_boost_disk(dl_id).unwrap();
    let mut op = accept_input(plugin, plugin, None, Some(dl_id));
    op.plugin_id = Some(plugin.into());
    op.subject = plugin.into();
    store.accept_download_operation(&op).unwrap();
    let hash = format!("hash-{plugin}");
    let reservation = store
        .reserve_boost_provisional(&ReserveBoostProvisionalInput {
            reservation_id: format!("res-{plugin}"),
            operation_id: op.operation_id.clone(),
            quota_key: format!("{plugin}:{dl_id}"),
            plugin_id: plugin.into(),
            site_id: None,
            downloader_id: dl_id,
            info_hash: Some(hash.clone()),
            estimated_bytes: estimate,
            expires_at: None,
            now_utc: 100,
        })
        .unwrap();
    CommitBoostFinalInput {
        operation_id: op.operation_id,
        expected_reservation_revision: reservation.revision,
        info_hash: hash,
        bytes_digest: format!("dig-{plugin}"),
        verified_bytes: 4096,
        disk_headroom_bytes: 12_000 - 5_000,
        disk_observation,
        budget_bytes: 100_000,
        max_add_per_hour: Some(4),
        max_active: Some(4),
        endpoint_fingerprint: None,
        submit_tags: None,
        requested_paused: None,
        mark_operation_submitting: true,
        now_utc: 100,
    }
}

fn settle_as_committed(store: &Store, input: &CommitBoostFinalInput) {
    let op = store
        .get_download_operation(&input.operation_id)
        .unwrap()
        .unwrap();
    store
        .reconcile_download_operation(&ReconcileDownloadOperationInput {
            operation_id: input.operation_id.clone(),
            expected_revision: op.revision,
            resolved_state: DownloadOperationState::Submitted,
            info_hash: Some(input.info_hash.clone()),
            session_id: None,
            task_instance_id: None,
            outcome_code: None,
            error_message: None,
            ownership: None,
            boost_task_fact: None,
            settle_subscribe_pending: false,
            now_utc: 100,
        })
        .unwrap();
}

#[test]
fn round32_shared_disk_final_rechecks_other_plugin_and_leaves_operation_unchanged() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let store = Store::open(dir.path()).unwrap();
    let dl = DownloaderId::new();
    let first = reserve_for_plugin(&store, dl, "cm.boost", 4096);
    let before_first = first.disk_observation.clone();
    store.commit_boost_final_reservation(&first).unwrap();
    let mut second = reserve_for_plugin(&store, dl, "org.example.brush", 4096);
    second.disk_observation = before_first;
    let err = store.commit_boost_final_reservation(&second);
    assert!(
        matches!(
            err,
            Err(StoreError::Plugin(PluginError::InsufficientDiskSpace))
        ),
        "4096 + 4096 exceeds 12000 - 5000: {err:?}"
    );
    assert_eq!(
        store
            .get_download_operation(&second.operation_id)
            .unwrap()
            .unwrap()
            .state,
        DownloadOperationState::Intent,
    );
    assert_eq!(
        store
            .get_boost_reservation_by_operation(&second.operation_id)
            .unwrap()
            .unwrap()
            .stage,
        BoostReservationStage::Provisional,
    );
    second.disk_headroom_bytes = 13_192 - 5_000;
    store
        .commit_boost_final_reservation(&second)
        .expect("exact floor; do not count own provisional twice");
}

#[test]
fn round32_shared_disk_final_rechecks_concurrent_submissions_with_underestimated_provisionals() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let store = Arc::new(Store::open(dir.path()).unwrap());
    let dl = DownloaderId::new();
    let first = reserve_for_plugin(&store, dl, "cm.boost", 1);
    let second = reserve_for_plugin(&store, dl, "org.example.brush", 1);
    let barrier = Arc::new(Barrier::new(2));
    let handles = [first, second].map(|input| {
        let store = Arc::clone(&store);
        let barrier = Arc::clone(&barrier);
        std::thread::spawn(move || {
            barrier.wait();
            store.commit_boost_final_reservation(&input)
        })
    });
    let results = handles.map(|h| h.join().unwrap());
    assert_eq!(
        results.iter().filter(|r| r.is_ok()).count(),
        1,
        "{results:?}"
    );
    assert_eq!(
        results
            .iter()
            .filter(|r| matches!(
                r,
                Err(StoreError::Plugin(PluginError::InsufficientDiskSpace))
            ))
            .count(),
        1,
        "{results:?}"
    );
}

#[test]
fn round32_shared_disk_final_charges_only_commits_overlapping_the_disk_observation() {
    for existed in [false, true] {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let store = Store::open(dir.path()).unwrap();
        let dl = DownloaderId::new();
        let old = existed.then(|| reserve_for_plugin(&store, dl, "cm.boost", 1));
        let before = store.observe_boost_disk(dl).unwrap();
        let first = old.unwrap_or_else(|| reserve_for_plugin(&store, dl, "cm.boost", 1));
        store.commit_boost_final_reservation(&first).unwrap();
        settle_as_committed(&store, &first);
        let mut second = reserve_for_plugin(&store, dl, "org.example.brush", 4096);
        let after = std::mem::replace(&mut second.disk_observation, before);
        let result = store.commit_boost_final_reservation(&second);
        assert!(
            matches!(
                result,
                Err(StoreError::Plugin(PluginError::InsufficientDiskSpace))
            ),
            "debit committed during disk read: {result:?}"
        );
        second.disk_observation = after;
        second.disk_headroom_bytes = 4096;
        store
            .commit_boost_final_reservation(&second)
            .expect("earlier commits already reflected in fresh reading or round bytes");
    }
}

#[test]
fn round32_shared_disk_final_counts_held_not_released_or_another_downloader() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let store = Store::open(dir.path()).unwrap();
    let dl = DownloaderId::new();
    let other = reserve_for_plugin(&store, DownloaderId::new(), "other", 4096);
    store.commit_boost_final_reservation(&other).unwrap();
    let held = reserve_for_plugin(&store, dl, "held", 4096);
    let other_held = store.commit_boost_final_reservation(&held).unwrap();
    let unknown = store
        .mark_boost_reservation_unknown_held(&held.operation_id, other_held.revision, 101)
        .unwrap();
    let mut next = reserve_for_plugin(&store, dl, "next", 4096);
    assert!(matches!(
        store.commit_boost_final_reservation(&next),
        Err(StoreError::Plugin(PluginError::InsufficientDiskSpace))
    ));
    store
        .release_boost_reservation(&held.operation_id, unknown.revision, 102)
        .unwrap();
    next.disk_headroom_bytes = 4096;
    store
        .commit_boost_final_reservation(&next)
        .expect("released and different downloader must not count");
}

#[test]
fn round32_shared_disk_final_counts_provisional_and_rejects_overflow() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let store = Store::open(dir.path()).unwrap();
    let dl = DownloaderId::new();
    let mut candidate = reserve_for_plugin(&store, dl, "new", 4096);
    reserve_for_plugin(&store, dl, "other", i64::MAX);
    assert!(matches!(
        store.commit_boost_final_reservation(&candidate),
        Err(StoreError::Plugin(PluginError::InsufficientDiskSpace))
    ));
    reserve_for_plugin(&store, dl, "another", i64::MAX);
    candidate.disk_headroom_bytes = u64::MAX;
    assert!(matches!(
        store.commit_boost_final_reservation(&candidate),
        Err(StoreError::Plugin(PluginError::InsufficientDiskSpace))
    ));
}

#[test]
fn round32_shared_disk_final_rejects_a_shifted_observation_boundary() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let store = Store::open(dir.path()).unwrap();
    let dl = DownloaderId::new();
    let first = reserve_for_plugin(&store, dl, "first", 1);
    let second = reserve_for_plugin(&store, dl, "second", 4096);
    // Simulate an identity-changing table rewrite between free-space IO and final.
    store
        .with_writer(store::Db::Subscribe, |conn| {
            conn.execute(
                "UPDATE boost_reservations SET rowid = rowid + 100 WHERE operation_id = ?1",
                [&first.operation_id],
            )?;
            Ok(())
        })
        .unwrap();
    assert!(store.commit_boost_final_reservation(&second).is_err());
}

#[test]
fn round32_reused_boost_task_does_not_protect_itself_as_an_ordinary_download() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let store = Store::open(dir.path()).unwrap();
    let dl = DownloaderId::new();
    let owner = accept_input("earlier", "ik-earlier", None, Some(dl));
    store.accept_download_operation(&owner).unwrap();
    let earlier = store
        .record_download_ownership(&RecordDownloadOwnershipInput {
            downloader_id: dl,
            ownership_tag: owner.ownership_tag,
            info_hash: Some("hash-reuse".into()),
            operation_id: owner.operation_id,
            subscribe_id: None,
            plugin_id: owner.plugin_id,
            subject: owner.subject,
            site_id: owner.site_id,
            enclosure: owner.enclosure,
            ownership_state: DownloadOwnershipState::Owned,
            provenance_kind: DownloadProvenanceKind::CreatedFresh,
            verified_bytes: Some(2048),
            bytes_digest: Some("dig-reuse".into()),
            endpoint_fingerprint: owner.endpoint_fingerprint,
            session_id: None,
            task_instance_id: None,
            fresh_creation_proof: None,
            now_utc: 99,
        })
        .unwrap();
    assert!(
        store
            .load_boost_protection_sets()
            .unwrap()
            .ordinary_downloaders
            .contains(&dl)
    );
    let rev = seed_provisional(&store, dl, "reuse", 100);
    let reservation = commit_final(&store, "reuse", rev, 10_000, Some(3), 101).unwrap();
    let op = store
        .get_download_operation(&reservation.operation_id)
        .unwrap()
        .unwrap();
    // A proven reuse has a fact bound to this operation but an earlier owner's tag.
    let mut fact = active_task_fact(dl, "reuse", 102);
    fact.task_fact_id = format!("tf-{}", op.operation_id);
    fact.ownership_tag = earlier.ownership_tag;
    assert_ne!(fact.ownership_tag, op.ownership_tag);
    store
        .reconcile_download_operation(&ReconcileDownloadOperationInput {
            operation_id: op.operation_id,
            expected_revision: op.revision,
            resolved_state: DownloadOperationState::Submitted,
            info_hash: Some(fact.info_hash.clone()),
            session_id: None,
            task_instance_id: None,
            outcome_code: Some("existing_owned".into()),
            error_message: None,
            ownership: None,
            boost_task_fact: Some(fact.clone()),
            settle_subscribe_pending: false,
            now_utc: 102,
        })
        .unwrap();
    let saved = store
        .get_boost_task_fact(&fact.task_fact_id)
        .unwrap()
        .unwrap();
    store
        .mark_boost_task_retained_with_paths(&saved.task_fact_id, saved.revision, 2048, None, 103)
        .unwrap();
    assert!(
        !store
            .load_boost_protection_sets()
            .unwrap()
            .ordinary_downloaders
            .contains(&dl)
    );

    // A second delivery carrying even the very same hash cannot borrow that proof.
    let mut other = reserve_for_plugin(&store, dl, "ordinary", 1);
    other.info_hash = saved.info_hash;
    store.commit_boost_final_reservation(&other).unwrap();
    settle_as_committed(&store, &other);
    assert!(
        store
            .load_boost_protection_sets()
            .unwrap()
            .ordinary_downloaders
            .contains(&dl)
    );
}
