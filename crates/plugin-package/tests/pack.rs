use plugin_package::{
    PackageError, PackagePolicy, build_deterministic_cmplugin_zip, is_forbidden_ui_asset_path,
    reject_yaml_anchors, validate_cmplugin_bytes, validate_safe_package_path,
};
use std::collections::BTreeMap;

const MINIMAL_COMPONENT_WASM: &[u8] =
    include_bytes!("../../plugin-host/tests/fixtures/policy.wasm");

fn sample_entries() -> BTreeMap<String, Vec<u8>> {
    let mut map = BTreeMap::new();
    map.insert(
        "plugin.toml".to_string(),
        br#"manifest_version = 1
id = "org.example.pack-test"
name = "Pack Test"
version = "1.0.0"
api = "1.0.0"
license = "MIT"
authors = ["Tester"]
description = "Pack test plugin"
config_schema = "schemas/config.schema.json"
state_schema = 1

[[components]]
id = "main"
entry = "components/main.wasm"
world = "crawler:plugin/hook-plugin@1.0.0"
permissions = []

[[components.hooks]]
id = "search.after"
priority = 100
"#
        .to_vec(),
    );
    map.insert(
        "schemas/config.schema.json".to_string(),
        br#"{"$schema":"https://json-schema.org/draft/2020-12/schema","type":"object","additionalProperties":false,"properties":{}}"#
            .to_vec(),
    );
    map.insert(
        "components/main.wasm".to_string(),
        MINIMAL_COMPONENT_WASM.to_vec(),
    );
    map
}

#[test]
fn deterministic_zip_round_trips_and_rejects_traversal_and_collisions() {
    let entries = sample_entries();
    let zip_a = build_deterministic_cmplugin_zip(&entries).expect("pack a");
    let zip_b = build_deterministic_cmplugin_zip(&entries).expect("pack b");
    assert_eq!(
        zip_a, zip_b,
        "deterministic pack output must match byte-for-byte"
    );

    let validated =
        validate_cmplugin_bytes(&zip_a, PackagePolicy::default()).expect("valid cmplugin zip");
    assert_eq!(validated.manifest.id, "org.example.pack-test");

    let mut bad_traversal = entries.clone();
    bad_traversal.insert("../evil.txt".to_string(), b"x".to_vec());
    assert!(matches!(
        build_deterministic_cmplugin_zip(&bad_traversal),
        Err(PackageError::UnsafePath { .. })
    ));

    let mut bad_collision = entries;
    bad_collision.insert("Plugin.toml".to_string(), b"dup".to_vec());
    assert!(matches!(
        build_deterministic_cmplugin_zip(&bad_collision),
        Err(PackageError::PathCollision { .. })
    ));
}

#[test]
fn exposes_shared_path_yaml_and_ui_asset_guards() {
    assert!(validate_safe_package_path("schemas/config.schema.json").is_ok());
    assert!(validate_safe_package_path("../escape").is_err());
    assert!(reject_yaml_anchors("id: demo\n", "sites/demo.yaml").is_ok());
    assert!(reject_yaml_anchors("a: &x\n  k: 1\n", "sites/demo.yaml").is_err());
    assert!(is_forbidden_ui_asset_path("ui/assets/index.html"));
    assert!(is_forbidden_ui_asset_path("ui/assets/app.js.map"));
    assert!(!is_forbidden_ui_asset_path("ui/assets/remoteEntry.js"));
}
