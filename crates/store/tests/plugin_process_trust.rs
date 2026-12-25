use store::Store;
use store::plugins::{
    GrantPluginProcessTrust, PluginActionOutcome, PluginError, RecordPluginActionReceipt,
};

#[test]
fn process_trust_supports_cas_grant_revoke_regrant_and_digest_isolation() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path()).unwrap();

    // Wrong initial expected_revision rejected.
    let bad = store.grant_process_trust(&GrantPluginProcessTrust {
        plugin_id: "cm.pan115".into(),
        package_sha256: "a".repeat(64),
        binary_sha256: "b".repeat(64),
        platform: "darwin-arm64".into(),
        granted_by_user_id: "u1".into(),
        granted_at: "2026-12-25T00:00:00Z".into(),
        expected_revision: 1,
    });
    assert!(matches!(
        bad,
        Err(store::StoreError::Plugin(PluginError::Conflict))
    ));

    let granted = store
        .grant_process_trust(&GrantPluginProcessTrust {
            plugin_id: "cm.pan115".into(),
            package_sha256: "a".repeat(64),
            binary_sha256: "b".repeat(64),
            platform: "darwin-arm64".into(),
            granted_by_user_id: "u1".into(),
            granted_at: "2026-12-25T00:00:00Z".into(),
            expected_revision: 0,
        })
        .unwrap();
    assert_eq!(granted.revision, 1);
    assert!(granted.revoked_at.is_none());
    assert!(
        store
            .get_active_process_trust("cm.pan115", &"a".repeat(64))
            .unwrap()
            .is_some()
    );
    // Upgraded package hash must not inherit old trust.
    assert!(
        store
            .get_active_process_trust("cm.pan115", &"c".repeat(64))
            .unwrap()
            .is_none()
    );

    let revoked = store
        .revoke_process_trust(
            "cm.pan115",
            &"a".repeat(64),
            granted.revision,
            "2026-12-25T01:00:00Z",
        )
        .unwrap();
    assert_eq!(revoked.revision, 2);
    assert!(revoked.revoked_at.is_some());
    assert!(
        store
            .get_active_process_trust("cm.pan115", &"a".repeat(64))
            .unwrap()
            .is_none()
    );

    let regranted = store
        .grant_process_trust(&GrantPluginProcessTrust {
            plugin_id: "cm.pan115".into(),
            package_sha256: "a".repeat(64),
            binary_sha256: "b".repeat(64),
            platform: "darwin-arm64".into(),
            granted_by_user_id: "u2".into(),
            granted_at: "2026-12-25T02:00:00Z".into(),
            expected_revision: revoked.revision,
        })
        .unwrap();
    assert_eq!(regranted.revision, 3);
    assert!(regranted.revoked_at.is_none());
}

#[test]
fn plugin_action_receipts_are_idempotent_on_replay() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path()).unwrap();

    let first = store
        .record_action_receipt(&RecordPluginActionReceipt {
            plugin_id: "cm.pan115".into(),
            action_id: "act-1".into(),
            action_kind: "replace_with_strm".into(),
            library_id: Some("lib-1".into()),
            root_id: Some("root-1".into()),
            relative_path: Some("Movie.mkv".into()),
            outcome: PluginActionOutcome::Applied,
            detail: None,
            created_at: 1000,
        })
        .unwrap();
    assert_eq!(first.outcome, PluginActionOutcome::Applied);

    let replay = store
        .record_action_receipt(&RecordPluginActionReceipt {
            plugin_id: "cm.pan115".into(),
            action_id: "act-1".into(),
            action_kind: "replace_with_strm".into(),
            library_id: Some("lib-1".into()),
            root_id: Some("root-1".into()),
            relative_path: Some("Movie.mkv".into()),
            outcome: PluginActionOutcome::Rejected,
            detail: Some("should-not-overwrite".into()),
            created_at: 2000,
        })
        .unwrap();
    assert_eq!(replay.outcome, PluginActionOutcome::Applied);
    assert_eq!(replay.created_at, 1000);
    assert!(replay.detail.is_none());
}

#[test]
fn uninstalling_plugin_purges_process_trust_and_action_receipts() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path()).unwrap();
    let hash = "a".repeat(64);
    let ver = store::plugins::PluginVersionMetadata {
        plugin_id: "cm.pan115".into(),
        package_hash: hash.clone(),
        version: "0.1.0".into(),
        manifest_json: "{}".into(),
        config_schema_json: "{}".into(),
        state_schema: "1".into(),
        artifact_path: String::new(),
        package_source: "local".into(),
        ui_metadata_ref: None,
        credential_bound: false,
    };
    let installed = store.register_plugin_version(&ver, 0).unwrap();
    store
        .grant_process_trust(&GrantPluginProcessTrust {
            plugin_id: "cm.pan115".into(),
            package_sha256: hash.clone(),
            binary_sha256: "b".repeat(64),
            platform: "darwin-arm64".into(),
            granted_by_user_id: "u1".into(),
            granted_at: "2026-12-25T00:00:00Z".into(),
            expected_revision: 0,
        })
        .unwrap();
    store
        .record_action_receipt(&RecordPluginActionReceipt {
            plugin_id: "cm.pan115".into(),
            action_id: "act-purge".into(),
            action_kind: "replace_with_strm".into(),
            library_id: Some("lib-1".into()),
            root_id: None,
            relative_path: Some("Movie.mkv".into()),
            outcome: PluginActionOutcome::Applied,
            detail: None,
            created_at: 1000,
        })
        .unwrap();

    store
        .uninstall_plugin("cm.pan115", installed.revision, None, true)
        .unwrap();
    assert!(
        store
            .get_process_trust("cm.pan115", &hash)
            .unwrap()
            .is_none(),
        "uninstall must purge plugin_process_trust"
    );
    assert!(
        store
            .get_action_receipt("cm.pan115", "act-purge")
            .unwrap()
            .is_none(),
        "uninstall must purge plugin_action_receipts"
    );
}
