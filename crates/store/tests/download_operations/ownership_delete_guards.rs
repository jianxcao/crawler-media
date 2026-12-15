use domain::{DownloaderId, SubscribeId};
use store::download_operations::{
    DownloadOwnershipState, DownloadProvenanceKind, FreshCreationProof,
    RecordDownloadOwnershipInput,
};
use store::plugins::PluginError;
use store::{Store, StoreError};

use super::{accept_input, insert_subscribe, own_input};

#[test]
fn download_ownership_rejects_cross_op_ownerless_delete_while_allowing_same_op_and_matching_owner()
{
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let (dl_id, sub_a) = (DownloaderId::new(), SubscribeId::new());
    insert_subscribe(&store, sub_a, None);
    let (owned, del) = (
        DownloadOwnershipState::Owned,
        DownloadOwnershipState::Deleted,
    );
    let pa = Some("plugin.alpha");

    for (op, ik, sub) in [
        ("op-plugin-a", "ik-plugin-a", None),
        ("op-plugin-clean", "ik-plugin-clean", None),
        ("op-sub-a", "ik-sub-a", Some(sub_a)),
        ("op-sub-clean", "ik-sub-clean", Some(sub_a)),
        ("op-unrelated", "ik-unrelated", None),
    ] {
        store
            .accept_download_operation(&accept_input(op, ik, sub, Some(dl_id)))
            .unwrap();
    }

    for (tag, hash, op, sub, pid) in [
        ("tag-p-same", "aaaa1001", "op-plugin-a", None, pa),
        ("tag-p-cross", "aaaa1002", "op-plugin-a", None, pa),
        ("tag-s-same", "aaaa1003", "op-sub-a", Some(sub_a), None),
        ("tag-s-cross", "aaaa1004", "op-sub-a", Some(sub_a), None),
    ] {
        store
            .record_download_ownership(&own_input(dl_id, tag, Some(hash), op, sub, pid, owned))
            .unwrap();
    }

    for (tag, expected_op) in [
        ("tag-p-same", "op-plugin-a"),
        ("tag-p-cross", "op-plugin-a"),
        ("tag-s-same", "op-sub-a"),
        ("tag-s-cross", "op-sub-a"),
    ] {
        let res = store.record_download_ownership(&own_input(
            dl_id,
            tag,
            None,
            "op-unrelated",
            None,
            None,
            del,
        ));
        assert!(
            matches!(res, Err(StoreError::Plugin(PluginError::Conflict))),
            "expected Conflict on cross-op ownerless delete for {tag}, got {res:?}"
        );
        let row = store.get_download_ownership(dl_id, tag).unwrap().unwrap();
        assert_eq!(
            (row.ownership_state, row.operation_id.as_str()),
            (owned, expected_op)
        );
    }

    for (tag, op, req_sub, req_pid, exp_sub, exp_pid) in [
        ("tag-p-same", "op-plugin-a", None, None, None, pa),
        ("tag-s-same", "op-sub-a", None, None, Some(sub_a), None),
        ("tag-p-cross", "op-plugin-clean", None, pa, None, pa),
        (
            "tag-s-cross",
            "op-sub-clean",
            Some(sub_a),
            None,
            Some(sub_a),
            None,
        ),
    ] {
        let row = store
            .record_download_ownership(&own_input(dl_id, tag, None, op, req_sub, req_pid, del))
            .unwrap();
        assert_eq!(row.ownership_state, del);
        assert_eq!(row.operation_id, op);
        assert_eq!(
            (row.subscribe_id, row.plugin_id.as_deref()),
            (exp_sub, exp_pid)
        );
    }
}

#[test]
fn download_ownership_enforces_exact_owner_tuple_and_preserves_owner_on_delete() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let (dl_id, sub_a, sub_b) = (DownloaderId::new(), SubscribeId::new(), SubscribeId::new());
    insert_subscribe(&store, sub_a, None);
    insert_subscribe(&store, sub_b, None);
    let (owned, del) = (
        DownloadOwnershipState::Owned,
        DownloadOwnershipState::Deleted,
    );
    let (sa, sb) = (Some(sub_a), Some(sub_b));
    let (pa, pb) = (Some("plugin.alpha"), Some("plugin.beta"));

    for (op, ik, sub) in [
        ("op-sub-a", "ik-sub-a", sa),
        ("op-sub-b", "ik-sub-b", sb),
        ("op-manual", "ik-manual", None),
    ] {
        store
            .accept_download_operation(&accept_input(op, ik, sub, Some(dl_id)))
            .unwrap();
    }
    for (tag, hash, op, sub, pid) in [
        ("tag-sub", "aaaa0001", "op-sub-a", sa, None),
        ("tag-both", "aaaa0002", "op-sub-a", sa, pa),
        ("tag-man", "aaaa0003", "op-manual", None, None),
    ] {
        store
            .record_download_ownership(&own_input(dl_id, tag, Some(hash), op, sub, pid, owned))
            .unwrap();
    }

    for (tag, op, sub, pid, state) in [
        ("tag-sub", "op-sub-b", sb, None, owned),
        ("tag-sub", "op-sub-a", sa, pb, owned),
        ("tag-sub", "op-manual", None, None, owned),
        ("tag-both", "op-sub-b", sb, pa, owned),
        ("tag-both", "op-sub-a", sa, None, owned),
        ("tag-both", "op-manual", None, pa, owned),
        ("tag-both", "op-sub-a", sa, pb, owned),
        ("tag-both", "op-manual", None, None, owned),
        ("tag-both", "op-sub-b", sb, None, del),
        ("tag-man", "op-sub-a", sa, None, owned),
        ("tag-man", "op-manual", None, pa, owned),
        ("tag-man", "op-sub-a", sa, pa, owned),
    ] {
        let res =
            store.record_download_ownership(&own_input(dl_id, tag, None, op, sub, pid, state));
        assert!(
            matches!(res, Err(StoreError::Plugin(PluginError::Conflict))),
            "{tag}: {res:?}"
        );
    }

    let deleted = store
        .record_download_ownership(&own_input(
            dl_id, "tag-both", None, "op-sub-a", None, None, del,
        ))
        .unwrap();
    assert_eq!(
        (
            deleted.ownership_state,
            deleted.subscribe_id,
            deleted.plugin_id.as_deref()
        ),
        (del, sa, pa)
    );
}

#[test]
fn download_ownership_cross_tag_recreate_requires_valid_fresh_proof_and_keeps_same_tag_blocked() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let dl_id = DownloaderId::new();
    for (op, ik) in [("op-hist", "ik-hist"), ("op-new", "ik-new")] {
        store
            .accept_download_operation(&accept_input(op, ik, None, Some(dl_id)))
            .unwrap();
    }

    // Seed Foreign and Broken historical rows.
    for (tag, hash, state, prov) in [
        (
            "cm-op:hist-foreign",
            "feed0001",
            DownloadOwnershipState::Foreign,
            DownloadProvenanceKind::ExistingForeign,
        ),
        (
            "cm-op:hist-broken",
            "feed0002",
            DownloadOwnershipState::Broken,
            DownloadProvenanceKind::BrokenExisting,
        ),
    ] {
        store
            .record_download_ownership(&RecordDownloadOwnershipInput {
                downloader_id: dl_id,
                ownership_tag: tag.into(),
                info_hash: Some(hash.into()),
                operation_id: "op-hist".into(),
                subscribe_id: None,
                plugin_id: None,
                subject: "subject:recreate".into(),
                site_id: None,
                enclosure: "https://pt.example/x.torrent".into(),
                ownership_state: state,
                provenance_kind: prov,
                verified_bytes: None,
                bytes_digest: None,
                endpoint_fingerprint: Some("tx|http://127.0.0.1:1".into()),
                session_id: None,
                task_instance_id: None,
                fresh_creation_proof: None,
                now_utc: 100,
            })
            .unwrap();
    }

    let mk =
        |tag: &str, hash: &str, proof: Option<FreshCreationProof>| RecordDownloadOwnershipInput {
            downloader_id: dl_id,
            ownership_tag: tag.into(),
            info_hash: Some(hash.into()),
            operation_id: "op-new".into(),
            subscribe_id: None,
            plugin_id: None,
            subject: "subject:recreate".into(),
            site_id: None,
            enclosure: "https://pt.example/x.torrent".into(),
            ownership_state: DownloadOwnershipState::Owned,
            provenance_kind: DownloadProvenanceKind::CreatedFresh,
            verified_bytes: Some(4096),
            bytes_digest: Some("d1".into()),
            endpoint_fingerprint: Some("tx|http://127.0.0.1:1".into()),
            session_id: Some("sess-1".into()),
            task_instance_id: Some("7".into()),
            fresh_creation_proof: proof,
            now_utc: 200,
        };

    // 1. Same-tag upgrade from Foreign/Broken MUST still fail even with proof.
    let same_tag_err = store.record_download_ownership(&mk(
        "cm-op:hist-foreign",
        "feed0001",
        Some(FreshCreationProof::CreationReceipt {
            endpoint: "tx|http://127.0.0.1:1".into(),
            session_id: "sess-1".into(),
            task_instance_id: "7".into(),
        }),
    ));
    assert!(matches!(
        same_tag_err,
        Err(StoreError::Plugin(PluginError::Conflict))
    ));

    // 2. Cross-tag CreatedFresh WITHOUT proof MUST still fail (provenance_kind alone is not proof).
    assert!(matches!(
        store.record_download_ownership(&mk("cm-op:new-1", "feed0001", None)),
        Err(StoreError::Plugin(PluginError::Conflict))
    ));

    // 3. Cross-tag with mismatched proof MUST fail.
    assert!(matches!(
        store.record_download_ownership(&mk(
            "cm-op:new-1",
            "feed0001",
            Some(FreshCreationProof::RemoteUniqueTag {
                ownership_tag: "cm-op:wrong".into(),
            }),
        )),
        Err(StoreError::Plugin(PluginError::Conflict))
    ));

    // 4. Cross-tag with valid CreationReceipt proof succeeds; old Foreign row stays Foreign.
    let created_f = store
        .record_download_ownership(&mk(
            "cm-op:new-1",
            "feed0001",
            Some(FreshCreationProof::CreationReceipt {
                endpoint: "tx|http://127.0.0.1:1".into(),
                session_id: "sess-1".into(),
                task_instance_id: "7".into(),
            }),
        ))
        .unwrap();
    assert_eq!(created_f.ownership_state, DownloadOwnershipState::Owned);
    assert_eq!(
        store
            .get_download_ownership(dl_id, "cm-op:hist-foreign")
            .unwrap()
            .unwrap()
            .ownership_state,
        DownloadOwnershipState::Foreign
    );

    // 5. Cross-tag with valid RemoteUniqueTag proof succeeds past historical Broken row.
    let created_b = store
        .record_download_ownership(&mk(
            "cm-op:new-2",
            "feed0002",
            Some(FreshCreationProof::RemoteUniqueTag {
                ownership_tag: "cm-op:new-2".into(),
            }),
        ))
        .unwrap();
    assert_eq!(created_b.ownership_state, DownloadOwnershipState::Owned);
    assert_eq!(
        store
            .get_download_ownership(dl_id, "cm-op:hist-broken")
            .unwrap()
            .unwrap()
            .ownership_state,
        DownloadOwnershipState::Broken
    );
}
