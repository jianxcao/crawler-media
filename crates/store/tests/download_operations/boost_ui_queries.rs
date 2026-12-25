use domain::{DownloaderId, SiteId};
use store::Store;
use store::download_operations::{
    AcceptDownloadOperationInput, BoostProtectionState, BoostTaskState, DownloadOwnershipState,
    DownloadProvenanceKind, RecordDownloadOwnershipInput, UpsertBoostTaskFactInput,
};

#[test]
fn owned_download_targets_match_strictly_on_operation_relation() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let pid = "org.example.boost";
    let dl_a = DownloaderId::new();
    let dl_b = DownloaderId::new();
    let site = SiteId::new();
    let now = 1_800_000_000i64;

    // Operation op-collide has NO download_ownership row of its own.
    // Another task fact on downloader B happens to share the string "op-collide" as task_fact_id,
    // and another task fact happens to share "op-tag-collide" as ownership_tag.
    for (op_id, dl) in [
        ("op-collide", dl_a),
        ("op-tag-collide", dl_a),
        ("op-real", dl_a),
    ] {
        store
            .accept_download_operation(&AcceptDownloadOperationInput {
                operation_id: op_id.into(),
                idempotency_key: format!("ik-{op_id}"),
                source_kind: "boost".into(),
                subscribe_id: None,
                plugin_id: Some(pid.into()),
                subject: pid.into(),
                cause_id: "test".into(),
                site_id: Some(site),
                downloader_id: Some(dl),
                endpoint_fingerprint: None,
                enclosure: format!("https://pt.example/{op_id}.torrent"),
                ownership_tag: format!("tag-for-{op_id}"),
                info_hash: Some(format!("deadbeef{:0>32}", op_id.len())),
                bytes_digest: Some(format!("dig-{op_id}")),
                verified_bytes: Some(512),
                request_digest: format!("req-{op_id}"),
                now_utc: now,
            })
            .unwrap();
    }

    // Colliding task fact PK on dl_b (belongs to op-other-pk, NOT op-collide).
    store
        .accept_download_operation(&AcceptDownloadOperationInput {
            operation_id: "op-other-pk".into(),
            idempotency_key: "ik-other-pk".into(),
            source_kind: "boost".into(),
            subscribe_id: None,
            plugin_id: Some(pid.into()),
            subject: pid.into(),
            cause_id: "test".into(),
            site_id: Some(site),
            downloader_id: Some(dl_b),
            endpoint_fingerprint: None,
            enclosure: "https://pt.example/other-pk.torrent".into(),
            ownership_tag: "tag-other-pk".into(),
            info_hash: Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into()),
            bytes_digest: Some("dig-other-pk".into()),
            verified_bytes: Some(512),
            request_digest: "req-other-pk".into(),
            now_utc: now,
        })
        .unwrap();
    store
        .record_download_ownership(&RecordDownloadOwnershipInput {
            downloader_id: dl_b,
            ownership_tag: "tag-other-pk".into(),
            info_hash: Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into()),
            operation_id: "op-other-pk".into(),
            subscribe_id: None,
            plugin_id: Some(pid.into()),
            subject: pid.into(),
            site_id: Some(site),
            enclosure: "https://pt.example/other-pk.torrent".into(),
            ownership_state: DownloadOwnershipState::Owned,
            provenance_kind: DownloadProvenanceKind::CreatedFresh,
            verified_bytes: Some(512),
            bytes_digest: Some("dig-other-pk".into()),
            endpoint_fingerprint: None,
            session_id: None,
            task_instance_id: None,
            fresh_creation_proof: None,
            now_utc: now,
        })
        .unwrap();
    store
        .upsert_boost_task_fact(&UpsertBoostTaskFactInput {
            task_fact_id: "op-collide".into(),
            plugin_id: pid.into(),
            quota_key: format!("{pid}:{dl_b}"),
            downloader_id: dl_b,
            ownership_tag: "tag-other-pk".into(),
            info_hash: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            site_id: Some(site),
            state: BoostTaskState::Seeding,
            occupied_bytes: 512,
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
        })
        .unwrap();

    // Colliding ownership_tag on dl_b (belongs to op-other-tag, NOT op-tag-collide).
    store
        .record_download_ownership(&RecordDownloadOwnershipInput {
            downloader_id: dl_b,
            ownership_tag: "op-tag-collide".into(),
            info_hash: Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into()),
            operation_id: "op-other-pk".into(),
            subscribe_id: None,
            plugin_id: Some(pid.into()),
            subject: pid.into(),
            site_id: Some(site),
            enclosure: "https://pt.example/other-tag.torrent".into(),
            ownership_state: DownloadOwnershipState::Owned,
            provenance_kind: DownloadProvenanceKind::CreatedFresh,
            verified_bytes: Some(512),
            bytes_digest: Some("dig-other-tag".into()),
            endpoint_fingerprint: None,
            session_id: None,
            task_instance_id: None,
            fresh_creation_proof: None,
            now_utc: now,
        })
        .unwrap();

    // Legitimate ownership + task fact for op-real on dl_a.
    store
        .record_download_ownership(&RecordDownloadOwnershipInput {
            downloader_id: dl_a,
            ownership_tag: "tag-for-op-real".into(),
            info_hash: Some("cccccccccccccccccccccccccccccccccccccccc".into()),
            operation_id: "op-real".into(),
            subscribe_id: None,
            plugin_id: Some(pid.into()),
            subject: pid.into(),
            site_id: Some(site),
            enclosure: "https://pt.example/op-real.torrent".into(),
            ownership_state: DownloadOwnershipState::Owned,
            provenance_kind: DownloadProvenanceKind::CreatedFresh,
            verified_bytes: Some(512),
            bytes_digest: Some("dig-op-real".into()),
            endpoint_fingerprint: None,
            session_id: None,
            task_instance_id: None,
            fresh_creation_proof: None,
            now_utc: now,
        })
        .unwrap();
    store
        .upsert_boost_task_fact(&UpsertBoostTaskFactInput {
            task_fact_id: "tf-real".into(),
            plugin_id: pid.into(),
            quota_key: format!("{pid}:{dl_a}"),
            downloader_id: dl_a,
            ownership_tag: "tag-for-op-real".into(),
            info_hash: "cccccccccccccccccccccccccccccccccccccccc".into(),
            site_id: Some(site),
            state: BoostTaskState::Seeding,
            occupied_bytes: 512,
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
        })
        .unwrap();

    let map = store
        .owned_download_targets_for_operations(
            pid,
            &[
                "op-collide".into(),
                "op-tag-collide".into(),
                "op-real".into(),
            ],
        )
        .unwrap();
    assert!(
        !map.contains_key("op-collide"),
        "must not match task_fact_id collision: {map:?}"
    );
    assert!(
        !map.contains_key("op-tag-collide"),
        "must not match ownership_tag collision: {map:?}"
    );
    assert_eq!(map.get("op-real").unwrap().display_id(), "tf-real");

    // Manual alias lookup still finds the colliding task_fact_id directly.
    let manual = store.owned_download_candidates(pid, "op-collide").unwrap();
    assert_eq!(manual.len(), 1);
    assert_eq!(manual[0].display_id(), "op-collide");
}
