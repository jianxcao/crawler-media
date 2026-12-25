use std::collections::BTreeMap;

use plugin_package::{
    PackageError, PackagePolicy, PluginRuntime, build_deterministic_cmplugin_zip,
    validate_cmplugin_bytes, validate_manifest_toml,
};
use sha2::{Digest, Sha256};

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn process_manifest_toml(bin_sha: &str, extra_permissions: &str, extra_endpoints: &str) -> String {
    format!(
        r#"
manifest_version = 1
id = "cm.pan115"
name = "115 Plugin"
version = "1.0.0"
api = "1.0.0"
license = "MIT"
authors = ["crawler-media"]
description = "Process plugin test"
config_schema = "schemas/config.json"
state_schema = 1
runtime = "process"

[process]
health_path = "/health"
startup_timeout_secs = 10
drain_timeout_secs = 30
max_restart_attempts = 5
writable_dir_slots = ["strm_output"]

[process.binaries."linux-amd64"]
path = "bin/cm-pan115-linux-amd64"
sha256 = "{bin_sha}"

[[components]]
id = "main"
entry = "process"
world = "process-plugin"
permissions = [
  "events:transfer.completed",
  "library:read",
  "command:library.replace-with-strm",
  "command:library.refresh",
  "endpoints:public",
  "endpoints:external-redirect"{extra_permissions}
]

[[components.events]]
id = "transfer.completed"

[[components.endpoints]]
id = "admin-api"
method = "ANY"
path = "/admin/*"
auth = "admin"
input_schema = "{{}}"
streaming = true

[[components.endpoints]]
id = "public-play"
method = "GET"
path = "/play/*"
auth = "public"
input_schema = "{{}}"
allow_external_redirect = true
streaming = true
{extra_endpoints}
"#
    )
}

#[test]
fn valid_process_cmplugin_package_passes_validation() {
    let bin_bytes = b"fake-elf-binary-payload".to_vec();
    let bin_sha = sha256_hex(&bin_bytes);
    let toml = process_manifest_toml(&bin_sha, "", "");

    let mut entries = BTreeMap::new();
    entries.insert("plugin.toml".to_string(), toml.into_bytes());
    entries.insert(
        "schemas/config.json".to_string(),
        br#"{"type":"object","properties":{},"additionalProperties":false}"#.to_vec(),
    );
    entries.insert("bin/cm-pan115-linux-amd64".to_string(), bin_bytes.clone());

    let zip = build_deterministic_cmplugin_zip(&entries).unwrap();
    let validated = validate_cmplugin_bytes(&zip, PackagePolicy::default()).unwrap();
    assert_eq!(validated.manifest.runtime, PluginRuntime::Process);
    assert_eq!(
        validated.process_binaries.get("linux-amd64"),
        Some(&bin_bytes)
    );
}

#[test]
fn process_manifest_rejects_invalid_configurations() {
    let sha = "a".repeat(64);
    let missing_process = process_manifest_toml(&sha, "", "")
        .split("[process]")
        .next()
        .unwrap()
        .to_string();
    assert!(validate_manifest_toml(&missing_process).is_err());

    let bad_platform = process_manifest_toml(&sha, "", "").replace("linux-amd64", "windows-amd64");
    assert!(validate_manifest_toml(&bad_platform).is_err());

    let bad_path =
        process_manifest_toml(&sha, "", "").replace("bin/cm-pan115-linux-amd64", "../escape");
    assert!(validate_manifest_toml(&bad_path).is_err());

    let public_post = process_manifest_toml(
        &sha,
        "",
        r#"
[[components.endpoints]]
id = "bad-pub"
method = "POST"
path = "/hook"
auth = "public"
input_schema = "{}"
"#,
    );
    assert!(validate_manifest_toml(&public_post).is_err());

    let missing_ev_perm =
        process_manifest_toml(&sha, "", "").replace("\"events:transfer.completed\",", "");
    assert!(validate_manifest_toml(&missing_ev_perm).is_err());

    let missing_pub_perm = process_manifest_toml(&sha, "", "").replace("\"endpoints:public\",", "");
    assert!(validate_manifest_toml(&missing_pub_perm).is_err());

    let missing_redir_perm =
        process_manifest_toml(&sha, "", "").replace(",\n  \"endpoints:external-redirect\"", "");
    assert!(validate_manifest_toml(&missing_redir_perm).is_err());
}

#[test]
fn wasm_manifest_rejects_public_endpoint_and_events_table() {
    let toml = r#"
manifest_version = 1
id = "org.example.wasm"
name = "WASM"
version = "1.0.0"
api = "1.0.0"
license = "MIT"
authors = ["me"]
description = "test"
config_schema = "schemas/config.json"
state_schema = 1

[[components]]
id = "ep"
entry = "components/ep.wasm"
world = "crawler:plugin/endpoint-plugin@1.0.0"
permissions = ["endpoints"]

[[components.endpoints]]
id = "pub"
method = "GET"
path = "/play"
auth = "public"
input_schema = "schemas/in.json"
"#;
    assert!(validate_manifest_toml(toml).is_err());
}

#[test]
fn process_package_rejects_binary_sha256_mismatch_and_setuid_bit() {
    let bin_bytes = b"real-binary".to_vec();
    let wrong_sha = "b".repeat(64);
    let toml = process_manifest_toml(&wrong_sha, "", "");
    let mut entries = BTreeMap::new();
    entries.insert("plugin.toml".to_string(), toml.into_bytes());
    entries.insert(
        "schemas/config.json".to_string(),
        br#"{"type":"object","properties":{},"additionalProperties":false}"#.to_vec(),
    );
    entries.insert("bin/cm-pan115-linux-amd64".to_string(), bin_bytes.clone());
    let zip = build_deterministic_cmplugin_zip(&entries).unwrap();
    assert!(validate_cmplugin_bytes(&zip, PackagePolicy::default()).is_err());

    // Flip unix mode in central directory external_attr to include setuid (0o104755).
    let right_sha = sha256_hex(&bin_bytes);
    let toml_ok = process_manifest_toml(&right_sha, "", "");
    entries.insert("plugin.toml".to_string(), toml_ok.into_bytes());
    let mut zip_setuid = build_deterministic_cmplugin_zip(&entries).unwrap();
    let needle = b"bin/cm-pan115-linux-amd64";
    // Last occurrence is inside the Central Directory header.
    let name_pos = zip_setuid
        .windows(needle.len())
        .rposition(|w| w == needle)
        .unwrap();
    let cd_hdr = name_pos - 46;
    let mode_attr: u32 = 0o104755u32 << 16;
    zip_setuid[cd_hdr + 38..cd_hdr + 42].copy_from_slice(&mode_attr.to_le_bytes());
    assert!(matches!(
        validate_cmplugin_bytes(&zip_setuid, PackagePolicy::default()),
        Err(PackageError::ForbiddenExecutable(_))
    ));
}
