use plugin_cli::run;
use plugin_package::{PackagePolicy, PluginRuntime, validate_cmplugin_bytes};
use sha2::{Digest, Sha256};
use std::fs;
use tempfile::TempDir;

fn args(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_string()).collect()
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn write_process_project(dir: &std::path::Path, bin_bytes: &[u8], declared_sha: &str) {
    fs::create_dir_all(dir.join("bin")).expect("mkdir bin");
    fs::create_dir_all(dir.join("schemas")).expect("mkdir schemas");
    fs::write(dir.join("bin/demo-linux-amd64"), bin_bytes).expect("write bin");
    fs::write(
        dir.join("schemas/config.schema.json"),
        r#"{"$schema":"https://json-schema.org/draft/2020-12/schema","type":"object","additionalProperties":false,"properties":{}}"#,
    )
    .expect("write schema");
    let manifest = format!(
        r#"manifest_version = 1
id = "cm.process-demo"
name = "Process Demo"
version = "0.1.0"
api = "1.0.0"
runtime = "process"
license = "MIT"
authors = ["Tester"]
description = "Demo process plugin"
config_schema = "schemas/config.schema.json"
state_schema = 1

[process]
health_path = "/healthz"
startup_timeout_secs = 15
drain_timeout_secs = 10

[process.binaries.linux-amd64]
path = "bin/demo-linux-amd64"
sha256 = "{declared_sha}"

[[components]]
id = "main"
entry = "process"
world = "process-plugin"
permissions = [
  "library:read",
  "events:transfer.completed",
  "command:library.replace-with-strm",
  "endpoints",
  "endpoints:public",
  "endpoints:external-redirect",
]

[[components.events]]
id = "transfer.completed"

[[components.endpoints]]
id = "play"
method = "GET"
path = "/play/*"
auth = "public"
allow_external_redirect = true
streaming = true
input_schema = "{{}}"
capabilities = []
"#
    );
    fs::write(dir.join("plugin.toml"), manifest).expect("write manifest");
}

#[test]
fn validate_and_pack_process_plugin_project() {
    let tmp = TempDir::new().expect("tmp");
    let proj = tmp.path().join("proc");
    let bin = b"\x7fELFfake-process-binary".to_vec();
    let sha = sha256_hex(&bin);
    write_process_project(&proj, &bin, &sha);

    run(&args(&["validate", &proj.to_string_lossy()])).expect("validate process project");

    let out = tmp.path().join("cm.process-demo.cmplugin");
    run(&args(&[
        "pack",
        &proj.to_string_lossy(),
        "--output",
        &out.to_string_lossy(),
    ]))
    .expect("pack process project");

    let pkg_bytes = fs::read(&out).expect("read pkg");
    let validated = validate_cmplugin_bytes(&pkg_bytes, PackagePolicy::default())
        .expect("validate packed process cmplugin");
    assert_eq!(validated.manifest.runtime, PluginRuntime::Process);
    assert_eq!(
        validated
            .process_binaries
            .get("linux-amd64")
            .map(Vec::as_slice),
        Some(bin.as_slice())
    );
}

#[test]
fn validate_and_pack_reject_process_binary_sha256_mismatch() {
    let tmp = TempDir::new().expect("tmp");
    let proj = tmp.path().join("proc-bad");
    let bin = b"\x7fELFfake-process-binary".to_vec();
    let wrong_sha = "0".repeat(64);
    write_process_project(&proj, &bin, &wrong_sha);

    let err = run(&args(&["validate", &proj.to_string_lossy()]))
        .expect_err("must reject sha256 mismatch");
    assert!(
        err.to_string().contains("sha256 mismatch"),
        "unexpected error: {err}"
    );
}
