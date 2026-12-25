#![allow(dead_code)]

use flate2::Compression;
use flate2::write::DeflateEncoder;
use sha2::{Digest, Sha256};
use std::io::Write;

pub const MINIMAL_WASM: &[u8] = b"\0asm\x0d\x00\x01\x00";

#[derive(Clone)]
pub struct ZipEntrySpec {
    pub name: Vec<u8>,
    pub compressed_data: Vec<u8>,
    pub method: u16,
    pub flags: u16,
    pub crc32: u32,
    pub claimed_uncompressed_size: u32,
    pub external_attr: u32,
    pub version_made_by: u16,
    pub extra: Vec<u8>,
}

impl ZipEntrySpec {
    pub fn stored(name: &str, data: &[u8]) -> Self {
        let crc = crc32fast::hash(data);
        Self {
            name: name.as_bytes().to_vec(),
            compressed_data: data.to_vec(),
            method: 0,
            flags: 0,
            crc32: crc,
            claimed_uncompressed_size: data.len() as u32,
            external_attr: 0o100644 << 16,
            version_made_by: (3 << 8) | 20,
            extra: Vec::new(),
        }
    }

    pub fn deflated(name: &str, data: &[u8]) -> Self {
        let crc = crc32fast::hash(data);
        let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
        enc.write_all(data).expect("deflate write");
        let compressed = enc.finish().expect("deflate finish");
        Self {
            name: name.as_bytes().to_vec(),
            compressed_data: compressed,
            method: 8,
            flags: 0,
            crc32: crc,
            claimed_uncompressed_size: data.len() as u32,
            external_attr: 0o100644 << 16,
            version_made_by: (3 << 8) | 20,
            extra: Vec::new(),
        }
    }

    pub fn dir(name: &str) -> Self {
        Self {
            name: name.as_bytes().to_vec(),
            compressed_data: Vec::new(),
            method: 0,
            flags: 0,
            crc32: 0,
            claimed_uncompressed_size: 0,
            external_attr: (0o040755 << 16) | 0x10,
            version_made_by: (3 << 8) | 20,
            extra: Vec::new(),
        }
    }
}

pub fn build_zip(entries: &[ZipEntrySpec]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut cd = Vec::new();

    for entry in entries {
        let lfh_offset = out.len() as u32;
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&entry.flags.to_le_bytes());
        out.extend_from_slice(&entry.method.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&entry.crc32.to_le_bytes());
        out.extend_from_slice(&(entry.compressed_data.len() as u32).to_le_bytes());
        out.extend_from_slice(&entry.claimed_uncompressed_size.to_le_bytes());
        out.extend_from_slice(&(entry.name.len() as u16).to_le_bytes());
        out.extend_from_slice(&(entry.extra.len() as u16).to_le_bytes());
        out.extend_from_slice(&entry.name);
        out.extend_from_slice(&entry.extra);
        out.extend_from_slice(&entry.compressed_data);

        cd.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        cd.extend_from_slice(&entry.version_made_by.to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&entry.flags.to_le_bytes());
        cd.extend_from_slice(&entry.method.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&entry.crc32.to_le_bytes());
        cd.extend_from_slice(&(entry.compressed_data.len() as u32).to_le_bytes());
        cd.extend_from_slice(&entry.claimed_uncompressed_size.to_le_bytes());
        cd.extend_from_slice(&(entry.name.len() as u16).to_le_bytes());
        cd.extend_from_slice(&(entry.extra.len() as u16).to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&entry.external_attr.to_le_bytes());
        cd.extend_from_slice(&lfh_offset.to_le_bytes());
        cd.extend_from_slice(&entry.name);
        cd.extend_from_slice(&entry.extra);
    }

    let cd_offset = out.len() as u32;
    let cd_size = cd.len() as u32;
    out.extend_from_slice(&cd);

    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

pub fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    let d = Sha256::digest(data);
    let mut out = [0u8; 32];
    out.copy_from_slice(&d);
    out
}

pub fn sha256_hex(data: &[u8]) -> String {
    hex_lower(&sha256_bytes(data))
}

pub fn hex_lower(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

pub fn minimal_config_schema_json() -> &'static str {
    r#"{
  "$schema": "https://json-schema.org/draft/2020-12/schema",
  "type": "object",
  "additionalProperties": false,
  "required": ["enabled"],
  "properties": {
    "enabled": { "type": "boolean", "default": true }
  }
}"#
}

pub fn minimal_hook_manifest_toml() -> &'static str {
    r#"manifest_version = 1
id = "org.example.hook-demo"
name = "Hook Demo"
version = "1.0.0"
api = "1.0.0"
license = "MIT"
authors = ["Example Author"]
description = "Minimal hook plugin"
config_schema = "schemas/config.schema.json"
state_schema = 1

[[components]]
id = "policy"
entry = "components/policy.wasm"
world = "crawler:plugin/hook-plugin@1.0.0"
permissions = ["hooks:search.after"]

[[components.hooks]]
id = "search.after"
priority = 100
"#
}

pub fn minimal_site_yaml(id: &str) -> String {
    format!(
        "id: {id}\nframework: nexusphp\nsearch:\n  path: /torrents.php\n  query_param: search\n"
    )
}

pub fn build_minimal_hook_zip() -> Vec<u8> {
    build_zip(&[
        ZipEntrySpec::stored("plugin.toml", minimal_hook_manifest_toml().as_bytes()),
        ZipEntrySpec::stored(
            "schemas/config.schema.json",
            minimal_config_schema_json().as_bytes(),
        ),
        ZipEntrySpec::stored("components/policy.wasm", MINIMAL_WASM),
    ])
}
