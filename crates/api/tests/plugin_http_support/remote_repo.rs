use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use plugin_package::build_deterministic_cmplugin_zip;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

pub fn build_signed_ui_fixture(plugin_id: &str, version: &str, remote_name: &str) -> Vec<u8> {
    let remote_js = format!("export const ver = '{version}';\n");
    let manifest_bytes = serde_json::to_vec_pretty(&json!({
        "version": 1,
        "files": [{
            "path": "ui/assets/remoteEntry.js",
            "sha256": sha256_hex(remote_js.as_bytes()),
            "size": remote_js.len(),
            "content_type": "application/javascript"
        }]
    }))
    .unwrap();
    let toml = format!(
        r#"manifest_version = 1
id = "{plugin_id}"
name = "测试插件"
version = "{version}"
api = "1.0.0"
license = "MIT"
authors = ["Test"]
description = "UI trust_ui test fixture"
config_schema = "schemas/config.schema.json"
state_schema = 1

[ui]
kind = "federation-react"
contract = "1.0.0"
react = "19.3.0"
react_dom = "19.3.0"
remote_name = "{remote_name}"
entry = "ui/assets/remoteEntry.js"
asset_manifest = "ui/asset-manifest.json"
capabilities = []

[[ui.surfaces]]
kind = "config"
id = "settings"
expose = "./Config"
title = "配置"
"#
    );
    let schema = br#"{"$schema":"https://json-schema.org/draft/2020-12/schema","type":"object","additionalProperties":false,"properties":{"mode":{"type":"string","default":"a"}}}"#;
    let entries = BTreeMap::from([
        ("plugin.toml".to_string(), toml.into_bytes()),
        ("schemas/config.schema.json".to_string(), schema.to_vec()),
        ("ui/asset-manifest.json".to_string(), manifest_bytes),
        (
            "ui/assets/remoteEntry.js".to_string(),
            remote_js.into_bytes(),
        ),
    ]);
    build_deterministic_cmplugin_zip(&entries).expect("zip")
}

pub type RouteTable = Vec<(String, &'static str, Vec<u8>)>;

pub struct StubRepoServer {
    pub addr: SocketAddr,
    stop: Arc<AtomicBool>,
    routes: Arc<std::sync::Mutex<RouteTable>>,
    handle: Option<std::thread::JoinHandle<()>>,
}

pub fn pkg_route(path: &str, b: &[u8]) -> (String, &'static str, Vec<u8>) {
    (path.into(), "application/octet-stream", b.to_vec())
}

pub fn sig_route(path: &str, s: String) -> (String, &'static str, Vec<u8>) {
    (path.into(), "text/plain", s.into_bytes())
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn handle_conn(mut stream: TcpStream, routes: &std::sync::Mutex<RouteTable>) {
    let _ = stream.set_nonblocking(false);
    let mut buf = [0u8; 4096];
    let n = stream.read(&mut buf).unwrap_or(0);
    let path = String::from_utf8_lossy(&buf[..n])
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .unwrap_or("/")
        .to_string();
    let hit = routes
        .lock()
        .expect("lock")
        .iter()
        .find(|(p, _, _)| p == &path)
        .map(|(_, ct, b)| (*ct, b.clone()));
    match hit {
        Some((ct, body)) => {
            let hdr = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(hdr.as_bytes());
            let _ = stream.write_all(&body);
        }
        None => {
            let _ = stream.write_all(
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        }
    }
}

impl StubRepoServer {
    pub fn start(initial: RouteTable) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        listener.set_nonblocking(true).expect("nb");
        let addr = listener.local_addr().expect("addr");
        let stop = Arc::new(AtomicBool::new(false));
        let routes = Arc::new(std::sync::Mutex::new(initial));
        let (sb, rb) = (Arc::clone(&stop), Arc::clone(&routes));
        let handle = std::thread::spawn(move || {
            while !sb.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((s, _)) => handle_conn(s, &rb),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            addr,
            stop,
            routes,
            handle: Some(handle),
        }
    }

    pub fn set_route(&self, path: &str, ct: &'static str, body: Vec<u8>) {
        let mut guard = self.routes.lock().expect("lock");
        if let Some(ex) = guard.iter_mut().find(|(p, _, _)| p == path) {
            (ex.1, ex.2) = (ct, body);
        } else {
            guard.push((path.to_string(), ct, body));
        }
    }

    pub fn set_index(&self, plugins: Value) {
        let idx = json!({ "schema_version": 1, "plugins": plugins });
        self.set_route(
            "/index.json",
            "application/json",
            idx.to_string().into_bytes(),
        );
    }

    pub fn entry(
        &self,
        id: &str,
        name: &str,
        ver: &str,
        pkg: &str,
        sig: Option<&str>,
        sha: String,
    ) -> Value {
        let a = self.addr;
        json!({
            "id": id, "name": name, "version": ver, "description": "Integration test plugin",
            "authors": ["RepoTester"], "license": "MIT",
            "package_url": format!("http://{a}{pkg}"),
            "signature_url": sig.map(|s| format!("http://{a}{s}")),
            "sha256": sha, "capabilities": if sig.is_some() { json!(["kv"]) } else { json!([]) },
            "homepage": "https://example.com/plugin"
        })
    }
}

impl Drop for StubRepoServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect(self.addr);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}
