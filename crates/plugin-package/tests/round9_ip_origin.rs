use plugin_package::{PackagePolicy, validate_manifest_toml_with_policy};

#[test]
fn manifest_rejects_teredo_cloud_metadata_and_link_local_origins() {
    for bad_origin in [
        // Teredo client IPv4 = 169.254.169.254 (0xa9fe ^ 0xffff = 0x5601)
        "http://[2001:0:4136:e378:8000:63bf:5601:5601]",
        // Teredo server IPv4 = 169.254.169.254
        "http://[2001:0:a9fe:a9fe::1]",
        // Teredo client IPv4 = 100.100.100.200 (0x6464 ^ 0xffff = 0x9b9b, 0x64c8 ^ 0xffff = 0x9b37)
        "http://[2001:0:4136:e378:8000:63bf:9b9b:9b37]",
        // Teredo client IPv4 = 0.0.0.0 (0x0000 ^ 0xffff = 0xffff)
        "http://[2001:0:4136:e378:8000:63bf:ffff:ffff]",
    ] {
        let toml = format!(
            r#"manifest_version = 1
id = "org.example.r9-teredo"
name = "R9 Teredo"
version = "1.0.0"
api = "1.0.0"
license = "MIT"
authors = ["Tester"]
description = "Teredo test"
config_schema = "schemas/config.schema.json"
state_schema = 1

[[http]]
origin = "{bad_origin}"
path_prefix = "/api"
methods = ["GET"]

[[components]]
id = "policy"
entry = "components/policy.wasm"
world = "crawler:plugin/hook-plugin@1.0.0"
permissions = ["hooks:search.after"]

[[components.hooks]]
id = "search.after"
priority = 100
"#
        );
        let res = validate_manifest_toml_with_policy(&toml, &PackagePolicy::default());
        assert!(
            res.is_err(),
            "manifest must reject Teredo forbidden origin `{bad_origin}`"
        );
    }
}

#[test]
fn manifest_rejects_subnetted_rfc8215_nat64_forbidden_origins() {
    for bad_origin in [
        "http://[64:ff9b:1:1:100::a9fe:a9fe]",
        "http://[64:ff9b:1:808::a9fe:a9fe]",
        "http://[64:ff9b:1:808:a9:fefa:9fe0:0]",
        "http://[64:ff9b:1:8a9:fe:a9fe:0:0]",
        "http://[64:ff9b:1:808::]",
    ] {
        let toml = format!(
            r#"manifest_version = 1
id = "org.example.r11-nat64"
name = "R11 NAT64"
version = "1.0.0"
api = "1.0.0"
license = "MIT"
authors = ["Tester"]
description = "RFC 8215 NAT64 test"
config_schema = "schemas/config.schema.json"
state_schema = 1

[[http]]
origin = "{bad_origin}"
path_prefix = "/api"
methods = ["GET"]

[[components]]
id = "policy"
entry = "components/policy.wasm"
world = "crawler:plugin/hook-plugin@1.0.0"
permissions = ["hooks:search.after"]

[[components.hooks]]
id = "search.after"
priority = 100
"#
        );
        let res = validate_manifest_toml_with_policy(&toml, &PackagePolicy::default());
        assert!(
            res.is_err(),
            "manifest must reject subnetted RFC 8215 NAT64 forbidden origin `{bad_origin}`"
        );
    }
}
