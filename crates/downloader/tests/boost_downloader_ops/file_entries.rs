use super::*;

#[test]
fn round26_transmission_excludes_unwanted_unwritten_files() {
    let hash = sample_payload().info_hash().to_string();
    let hash_srv = hash.clone();
    let server = FakeServer::start(move |req, stream| {
        let req_json: serde_json::Value = req
            .raw
            .split_once("\r\n\r\n")
            .and_then(|(_, b)| serde_json::from_str(b).ok())
            .unwrap_or_default();
        let method = req_json["method"].as_str().unwrap_or("");
        let body = if method == "session-get" {
            r#"{"result":"success","arguments":{"rpc-version":17,"download-dir":"/tr/dl"}}"#
                .to_string()
        } else if method == "torrent-get" {
            let fields = req_json["arguments"]["fields"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            let wants_stats = fields.iter().any(|f| f.as_str() == Some("fileStats"));
            let mut row = serde_json::json!({
                "id": 7,
                "hashString": hash_srv,
                "downloadDir": "/tr/dl",
                "totalSize": 8192,
                "labels": ["crawler-media", "cm-op:1"],
                "files": [
                    { "name": "pack/A.mkv", "length": 4096, "bytesCompleted": 4096 },
                    { "name": "pack/B.mkv", "length": 4096, "bytesCompleted": 0 }
                ]
            });
            if wants_stats {
                row["fileStats"] = serde_json::json!([
                    { "wanted": true, "bytesCompleted": 4096 },
                    { "wanted": false, "bytesCompleted": 0 }
                ]);
            }
            serde_json::json!({
                "result": "success",
                "arguments": { "torrents": [row] }
            })
            .to_string()
        } else {
            r#"{"result":"success","arguments":{}}"#.to_string()
        };
        let resp = format!(
            "HTTP/1.1 200 OK\r\nX-Transmission-Session-Id: tr-r26-sess\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(resp.as_bytes());
    });

    let tr = TransmissionDownloader::connect(TransmissionConfig {
        url: format!("http://{}/transmission/rpc", server.addr()),
        username: None,
        password: None,
        path_maps: vec![PathMap {
            from: "/tr/dl".into(),
            to: PathBuf::from("/host/tr"),
        }],
    })
    .unwrap();

    let by_hash = tr.task_files_by_hash(&hash).unwrap().unwrap();
    assert_eq!(
        by_hash.files,
        vec![downloader::TaskFileEntry {
            path: PathBuf::from("/host/tr/pack/A.mkv"),
            length: 4096,
            complete: true,
        }]
    );
    assert_eq!(by_hash.total_bytes, 8192);

    let by_inst = tr
        .task_files_by_instance(&hash, "7", Some("tr-r26-sess"))
        .unwrap()
        .unwrap();
    assert_eq!(
        by_inst.files,
        vec![downloader::TaskFileEntry {
            path: PathBuf::from("/host/tr/pack/A.mkv"),
            length: 4096,
            complete: true,
        }]
    );
    assert_eq!(by_inst.total_bytes, 8192);
}

#[test]
fn round27_transmission_reports_zero_length_and_rejects_bytes_exceeding_length() {
    let hash = sample_payload().info_hash().to_string();
    let hash_srv = hash.clone();
    let invalid = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let inv_srv = invalid.clone();
    let server = FakeServer::start(move |req, stream| {
        let req_json: serde_json::Value = req
            .raw
            .split_once("\r\n\r\n")
            .and_then(|(_, b)| serde_json::from_str(b).ok())
            .unwrap_or_default();
        let method = req_json["method"].as_str().unwrap_or("");
        let body = if method == "session-get" {
            r#"{"result":"success","arguments":{"rpc-version":17,"download-dir":"/tr/dl"}}"#
                .to_string()
        } else if method == "torrent-get" {
            let row = if inv_srv.load(std::sync::atomic::Ordering::SeqCst) {
                serde_json::json!({
                    "id": 8,
                    "hashString": hash_srv,
                    "downloadDir": "/tr/dl",
                    "totalSize": 100,
                    "labels": ["crawler-media"],
                    "files": [{ "name": "bad.mkv", "length": 100, "bytesCompleted": 200 }],
                    "fileStats": [{ "wanted": true, "bytesCompleted": 200 }]
                })
            } else {
                serde_json::json!({
                    "id": 8,
                    "hashString": hash_srv,
                    "downloadDir": "/tr/dl",
                    "totalSize": 4096,
                    "labels": ["crawler-media"],
                    "files": [
                        { "name": "pack/A.mkv", "length": 4096, "bytesCompleted": 4096 },
                        { "name": "pack/B.mkv", "length": 0, "bytesCompleted": 0 }
                    ],
                    "fileStats": [
                        { "wanted": true, "bytesCompleted": 4096 },
                        { "wanted": true, "bytesCompleted": 0 }
                    ]
                })
            };
            serde_json::json!({ "result": "success", "arguments": { "torrents": [row] } })
                .to_string()
        } else {
            r#"{"result":"success","arguments":{}}"#.to_string()
        };
        let resp = format!(
            "HTTP/1.1 200 OK\r\nX-Transmission-Session-Id: tr-r27-sess\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(resp.as_bytes());
    });

    let tr = TransmissionDownloader::connect(TransmissionConfig {
        url: format!("http://{}/transmission/rpc", server.addr()),
        username: None,
        password: None,
        path_maps: vec![PathMap {
            from: "/tr/dl".into(),
            to: PathBuf::from("/host/tr"),
        }],
    })
    .unwrap();

    let files = tr.task_files_by_hash(&hash).unwrap().unwrap();
    assert_eq!(
        files.files,
        vec![
            downloader::TaskFileEntry {
                path: PathBuf::from("/host/tr/pack/A.mkv"),
                length: 4096,
                complete: true,
            },
            downloader::TaskFileEntry {
                path: PathBuf::from("/host/tr/pack/B.mkv"),
                length: 0,
                complete: true,
            },
        ]
    );

    invalid.store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(
        tr.task_files_by_hash(&hash).is_err(),
        "bytesCompleted > length must fail closed"
    );
}
