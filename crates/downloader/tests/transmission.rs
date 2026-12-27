#[path = "../../api/tests/support/lifecycle.rs"]
#[allow(dead_code)]
mod lifecycle;

use base64::Engine;
use lifecycle::FakeServer;
use std::io::Write;
use std::sync::Arc;

use parking_lot::Mutex;

use domain::{DownloaderId, SiteId, Torrent};
use downloader::{
    ClientSubmitResult, Downloader, DownloaderSet, MemoryDownloader, SubmitOptions, SubmitPayload,
    TransmissionConfig, TransmissionDownloader, parse_verified_torrent,
};

struct Capture {
    methods: Mutex<Vec<String>>,
    requests: Mutex<Vec<String>>,
    injected_torrents: Mutex<Option<String>>,
    injected_add: Mutex<Option<String>>,
    rpc_version: Mutex<u64>,
    drop_after_add: Mutex<bool>,
}

impl Capture {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            methods: Mutex::new(Vec::new()),
            requests: Mutex::new(Vec::new()),
            injected_torrents: Mutex::new(None),
            injected_add: Mutex::new(None),
            rpc_version: Mutex::new(17),
            drop_after_add: Mutex::new(false),
        })
    }
}

const SAMPLE_TORRENT: &[u8] =
    b"d8:announce10:https://pt4:infod6:lengthi1e4:name1:a12:piece lengthi16384e6:pieces20:aaaaaaaaaaaaaaaaaaaaee";

fn sample_payload() -> SubmitPayload {
    let parsed = parse_verified_torrent(SAMPLE_TORRENT).unwrap();
    SubmitPayload::TorrentBytes {
        bytes: parsed.bytes,
        bytes_digest: parsed.bytes_digest,
        info_hash: parsed.info_hash,
    }
}

fn default_options() -> SubmitOptions {
    SubmitOptions {
        ownership_tag: downloader::ownership_tag("https://pt.example/download.php?id=1"),
        ..Default::default()
    }
}

fn torrent() -> Torrent {
    Torrent {
        site_id: SiteId::new(),
        title: "The.Matrix.1999.2160p.BluRay.x265-GROUP".into(),
        enclosure: "https://pt.example/download.php?id=1".into(),
        size_bytes: Some(1),
        seeders: Some(1),
        free: true,
        free_2x: false,
        free_until: None,
        hr: Some(false),
        imdb_id: None,
        id: None,
        leechers: None,
        snatched: None,
        upload_time: None,
        detail_url: None,
        category: None,
        poster_url: None,
    }
}

fn serve(capture: Arc<Capture>, save_path: String) -> (String, FakeServer) {
    let server = FakeServer::start(move |request, stream| {
        let req = request.raw.clone();
        let method = if req.contains("session-get") {
            "session-get"
        } else if req.contains("torrent-add") {
            "torrent-add"
        } else if req.contains("torrent-get") {
            "torrent-get"
        } else if req.contains("torrent-remove") {
            "torrent-remove"
        } else if req.contains("torrent-set") {
            "torrent-set"
        } else {
            "unknown"
        };
        capture.methods.lock().push(method.into());
        if method == "torrent-add" || method == "torrent-remove" || method == "torrent-set" {
            capture.requests.lock().push(req.clone());
        }
        if method == "torrent-add" && *capture.drop_after_add.lock() {
            return;
        }
        let rpc_ver = *capture.rpc_version.lock();
        let body = match method {
            "session-get" => {
                format!(r#"{{"result":"success","arguments":{{"rpc-version":{rpc_ver}}}}}"#)
            }
            "torrent-add" => capture.injected_add.lock().clone().unwrap_or_else(|| {
                let parsed = parse_verified_torrent(SAMPLE_TORRENT).unwrap();
                format!(
                    r#"{{"result":"success","arguments":{{"torrent-added":{{"id":1,"hashString":"{}"}}}}}}"#,
                    parsed.info_hash
                )
            }),
            "torrent-set" => r#"{"result":"success","arguments":{}}"#.to_string(),
            "torrent-get" => {
                let injected = capture.injected_torrents.lock().clone();
                if let Some(custom) = injected {
                    custom
                } else {
                    let parsed = parse_verified_torrent(SAMPLE_TORRENT).unwrap();
                    format!(
                        r#"{{"result":"success","arguments":{{"torrents":[{{"id":1,"name":"The.Matrix.1999.2160p.BluRay.x265-GROUP","hashString":"{}","sizeWhenDone":1,"percentDone":1.0,"downloadDir":"{save_path}","error":0,"status":6,"labels":["crawler-media","{}"],"files":[{{"name":"matrix.mkv"}}]}}]}}}}"#,
                        parsed.info_hash,
                        downloader::ownership_tag("https://pt.example/download.php?id=1")
                    )
                }
            }
            "torrent-remove" => r#"{"result":"success","arguments":{}}"#.to_string(),
            _ => r#"{"result":"failure"}"#.to_string(),
        };
        let response = format!(
            "HTTP/1.1 200 OK\r\nX-Transmission-Session-Id: abc\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(response.as_bytes()).ok();
    });
    (format!("{}/transmission/rpc", server.url()), server)
}

#[test]
fn transmission_submit_verified_sends_base64_metainfo_without_filename_url() {
    let capture = Capture::new();
    *capture.injected_torrents.lock() =
        Some(r#"{"result":"success","arguments":{"torrents":[]}}"#.into());
    let (url, _server) = serve(capture.clone(), "/downloads".into());
    let dl = TransmissionDownloader::connect(TransmissionConfig {
        url,
        username: None,
        password: None,
        path_maps: vec![],
    })
    .unwrap();
    assert!(dl.supports_labels());

    let mut opts = default_options();
    opts.save_path = Some("/downloads/manual".into());
    opts.extra_tags = vec!["plugin:p1:tag".into()];
    let res = dl.submit_verified(&sample_payload(), &opts).unwrap();
    assert!(matches!(
        res,
        ClientSubmitResult::Added {
            already_owned: false,
            ..
        }
    ));

    let requests = capture.requests.lock();
    let add_req = requests.iter().find(|r| r.contains("torrent-add")).unwrap();
    let json_body: serde_json::Value =
        serde_json::from_str(add_req.split("\r\n\r\n").nth(1).unwrap()).unwrap();
    let args = &json_body["arguments"];
    assert!(args.get("filename").is_none());
    let metainfo_b64 = args["metainfo"].as_str().unwrap();
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(metainfo_b64)
        .unwrap();
    assert_eq!(decoded, SAMPLE_TORRENT);
    assert_eq!(args["download-dir"].as_str(), Some("/downloads/manual"));
}

#[test]
fn transmission_foreign_duplicate_and_unknown_outcomes_never_claim_tasks() {
    let capture = Capture::new();
    *capture.injected_torrents.lock() =
        Some(r#"{"result":"success","arguments":{"torrents":[]}}"#.into());
    *capture.injected_add.lock() = Some(
        r#"{"result":"success","arguments":{"torrent-duplicate":{"hashString":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","id":7}}}"#.into(),
    );
    let (url, _server) = serve(capture.clone(), "/downloads".into());
    let dl = TransmissionDownloader::connect(TransmissionConfig {
        url,
        username: None,
        password: None,
        path_maps: vec![],
    })
    .unwrap();

    let dup = dl
        .submit_verified(&sample_payload(), &default_options())
        .unwrap();
    assert!(matches!(dup, ClientSubmitResult::ForeignDuplicate { .. }));
    assert!(
        !capture
            .requests
            .lock()
            .iter()
            .any(|r| r.contains("torrent-set")),
        "foreign duplicate must never trigger torrent-set label claiming"
    );

    // Empty arguments: {} -> UnknownOutcome
    *capture.injected_add.lock() = Some(r#"{"result":"success","arguments":{}}"#.into());
    let empty_unknown = dl
        .submit_verified(&sample_payload(), &default_options())
        .unwrap();
    assert!(matches!(
        empty_unknown,
        ClientSubmitResult::UnknownOutcome { .. }
    ));

    // Post-send EOF -> UnknownOutcome
    *capture.drop_after_add.lock() = true;
    let eof_unknown = dl
        .submit_verified(&sample_payload(), &default_options())
        .unwrap();
    assert!(matches!(
        eof_unknown,
        ClientSubmitResult::UnknownOutcome { .. }
    ));
}

#[test]
fn transmission_rpc_below_16_reports_no_labels_and_queries_status_accurately() {
    let capture = Capture::new();
    *capture.rpc_version.lock() = 15;
    let parsed = parse_verified_torrent(SAMPLE_TORRENT).unwrap();
    *capture.injected_torrents.lock() = Some(format!(
        r#"{{"result":"success","arguments":{{"torrents":[{{"id":1,"hashString":"{}","error":0,"status":0}}]}}}}"#,
        parsed.info_hash
    ));
    let (url, _server) = serve(capture.clone(), "/downloads".into());
    let dl = TransmissionDownloader::connect(TransmissionConfig {
        url,
        username: None,
        password: None,
        path_maps: vec![],
    })
    .unwrap();
    assert!(!dl.supports_labels());

    let q = dl
        .query_task_status(&parsed.info_hash, &default_options().ownership_tag)
        .unwrap();
    assert!(q.exists);
    assert!(!q.owned_by_tag);
    assert!(!q.broken);
    assert!(q.paused);
}

#[test]
fn transmission_snapshots_preserve_metrics_and_only_mark_owned_tasks() {
    let capture = Capture::new();
    *capture.injected_torrents.lock() = Some(
        serde_json::json!({
            "result": "success", "arguments": {"torrents": [
                {"name": "owned", "hashString": "abc", "totalSize": 2048,
                 "percentDone": 0.5, "rateDownload": 100, "rateUpload": 20,
                 "downloadedEver": 1024, "uploadedEver": 256, "status": 4,
                 "labels": [downloader::TASK_TAG]},
                {"name": "foreign", "hashString": "def", "totalSize": 4096,
                 "percentDone": 1.0, "status": 0, "labels": ["other"]}
            ]}
        })
        .to_string(),
    );
    let (url, _server) = serve(capture, "/downloads".into());
    let dl = TransmissionDownloader::connect(TransmissionConfig {
        url,
        username: None,
        password: None,
        path_maps: vec![],
    })
    .unwrap();
    let rows = dl.task_snapshots().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].tag, downloader::TASK_TAG);
    assert_eq!(rows[1].tag, "");
}

#[test]
fn mixed_instances_coexist_and_optional_id_picks_default() {
    let dir = tempfile::tempdir().unwrap();
    let qbit_like = Arc::new(MemoryDownloader::new(dir.path().join("qbit")));
    let tr_like = Arc::new(MemoryDownloader::new(dir.path().join("tr")));
    let qbit_id = DownloaderId::new();
    let tr_id = DownloaderId::new();
    let set = DownloaderSet::new(
        qbit_id,
        [
            (qbit_id, qbit_like.clone() as Arc<dyn Downloader>),
            (tr_id, tr_like.clone() as Arc<dyn Downloader>),
        ]
        .into_iter()
        .collect(),
    )
    .unwrap();
    set.pick(None)
        .unwrap()
        .submit_verified(&sample_payload(), &default_options())
        .unwrap();
    set.pick(Some(tr_id))
        .unwrap()
        .submit_verified(&sample_payload(), &default_options())
        .unwrap();
    assert_eq!(qbit_like.submitted().len(), 1);
    assert_eq!(tr_like.submitted().len(), 1);
}

#[test]
fn transmission_completed_files_and_remove_work() {
    let capture = Capture::new();
    let (url, _server) = serve(capture.clone(), "/downloads".into());
    let dl = TransmissionDownloader::connect(TransmissionConfig {
        url,
        username: None,
        password: None,
        path_maps: vec![],
    })
    .unwrap();
    let files = dl.completed_files(&torrent()).unwrap();
    assert_eq!(files[0], std::path::Path::new("/downloads/matrix.mkv"));
    dl.remove(&torrent(), true).unwrap();
    assert!(
        capture
            .methods
            .lock()
            .contains(&"torrent-remove".to_string())
    );
}

#[test]
fn transmission_handles_409_session_challenge() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let conflicts = Arc::new(AtomicUsize::new(0));
    let authorized = Arc::new(AtomicUsize::new(0));
    let server = {
        let (conflicts, authorized) = (conflicts.clone(), authorized.clone());
        FakeServer::start(move |request, stream| {
            let req = &request.raw;
            let has_token = req.lines().any(|l| {
                let lower = l.to_ascii_lowercase();
                lower.starts_with("x-transmission-session-id:") && lower.contains("test-token-409")
            });
            let (status, body) = if has_token {
                authorized.fetch_add(1, Ordering::SeqCst);
                (
                    "200 OK",
                    r#"{"result":"success","arguments":{"rpc-version":16,"torrents":[]}}"#,
                )
            } else {
                conflicts.fetch_add(1, Ordering::SeqCst);
                ("409 Conflict", "")
            };
            let response = format!(
                "HTTP/1.1 {status}\r\nX-Transmission-Session-Id: test-token-409\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).ok();
        })
    };

    let dl = TransmissionDownloader::connect(TransmissionConfig {
        url: format!("{}/transmission/rpc", server.url()),
        username: None,
        password: None,
        path_maps: vec![],
    })
    .unwrap();
    assert_eq!(conflicts.load(Ordering::SeqCst), 1);
    let _ = dl.query_task_status("abcd", "tag").unwrap();
    assert_eq!(conflicts.load(Ordering::SeqCst), 1);
}

#[test]
fn debug_never_prints_the_password() {
    let config = TransmissionConfig {
        url: "http://127.0.0.1:9091".into(),
        username: Some("admin".into()),
        password: Some("transmission-password-secret".into()),
        path_maps: Vec::new(),
    };
    let rendered = format!("{config:?}");
    assert!(
        !rendered.contains("transmission-password-secret"),
        "Debug 不得输出 password: {rendered}"
    );
    assert!(rendered.contains("<redacted>"), "{rendered}");
    assert!(rendered.contains("127.0.0.1:9091"), "{rendered}");
    assert!(rendered.contains("admin"), "{rendered}");

    let anonymous = TransmissionConfig {
        url: "http://127.0.0.1:9091".into(),
        username: None,
        password: None,
        path_maps: Vec::new(),
    };
    assert!(
        format!("{anonymous:?}").contains("None"),
        "未配置口令应可诊断"
    );
}

#[test]
fn transmission_broken_foreign_task_returns_foreign_duplicate_when_labels_supported() {
    let capture = Capture::new();
    let parsed = parse_verified_torrent(SAMPLE_TORRENT).unwrap();
    let (url, _server) = serve(capture.clone(), "/downloads".into());
    let dl = TransmissionDownloader::connect(TransmissionConfig {
        url,
        username: None,
        password: None,
        path_maps: vec![],
    })
    .unwrap();
    assert!(dl.supports_labels());

    // Foreign broken task (labels = ["other"], error = 3) -> ForeignDuplicate
    *capture.injected_torrents.lock() = Some(format!(
        r#"{{"result":"success","arguments":{{"torrents":[{{"id":1,"hashString":"{}","error":3,"status":0,"labels":["other"]}}]}}}}"#,
        parsed.info_hash
    ));
    assert_eq!(
        dl.submit_verified(&sample_payload(), &default_options())
            .unwrap(),
        ClientSubmitResult::ForeignDuplicate {
            info_hash: parsed.info_hash.clone()
        }
    );

    // Instance-owned broken task (labels = ["cm-op:earlier"], error = 3) -> ExistingBroken
    *capture.injected_torrents.lock() = Some(format!(
        r#"{{"result":"success","arguments":{{"torrents":[{{"id":1,"hashString":"{}","error":3,"status":0,"labels":["cm-op:earlier"]}}]}}}}"#,
        parsed.info_hash
    ));
    assert_eq!(
        dl.submit_verified(&sample_payload(), &default_options())
            .unwrap(),
        ClientSubmitResult::ExistingBroken {
            info_hash: parsed.info_hash.clone()
        }
    );

    // RPC < 16 (no labels) broken task -> ExistingBroken
    let capture_v15 = Capture::new();
    *capture_v15.rpc_version.lock() = 15;
    *capture_v15.injected_torrents.lock() = Some(format!(
        r#"{{"result":"success","arguments":{{"torrents":[{{"id":1,"hashString":"{}","error":3,"status":0}}]}}}}"#,
        parsed.info_hash
    ));
    let (url_v15, _srv_v15) = serve(capture_v15, "/downloads".into());
    let dl_v15 = TransmissionDownloader::connect(TransmissionConfig {
        url: url_v15,
        username: None,
        password: None,
        path_maps: vec![],
    })
    .unwrap();
    assert!(!dl_v15.supports_labels());
    assert_eq!(
        dl_v15
            .submit_verified(&sample_payload(), &default_options())
            .unwrap(),
        ClientSubmitResult::ExistingBroken {
            info_hash: parsed.info_hash
        }
    );
}

#[test]
fn transmission_submit_verified_zero_limits_disable_speed_caps() {
    let capture = Capture::new();
    *capture.injected_torrents.lock() =
        Some(r#"{"result":"success","arguments":{"torrents":[]}}"#.into());
    let (url, _server) = serve(capture.clone(), "/downloads".into());
    let dl = TransmissionDownloader::connect(TransmissionConfig {
        url,
        username: None,
        password: None,
        path_maps: vec![],
    })
    .unwrap();

    let mut opts = default_options();
    opts.upload_limit = Some(0);
    opts.download_limit = Some(0);
    dl.submit_verified(&sample_payload(), &opts).unwrap();

    let set_body: serde_json::Value = {
        let requests = capture.requests.lock();
        let set_req = requests.iter().find(|r| r.contains("torrent-set")).unwrap();
        serde_json::from_str(set_req.split("\r\n\r\n").nth(1).unwrap()).unwrap()
    };
    let args = &set_body["arguments"];
    assert_eq!(args["uploadLimited"], serde_json::json!(false));
    assert!(args.get("uploadLimit").is_none(), "{args}");
    assert_eq!(args["downloadLimited"], serde_json::json!(false));
    assert!(args.get("downloadLimit").is_none(), "{args}");
}

#[test]
fn transmission_submit_verified_rejects_comma_and_control_chars_in_tags() {
    let capture = Capture::new();
    *capture.injected_torrents.lock() =
        Some(r#"{"result":"success","arguments":{"torrents":[]}}"#.into());
    let (url, _server) = serve(capture, "/downloads".into());
    let dl = TransmissionDownloader::connect(TransmissionConfig {
        url,
        username: None,
        password: None,
        path_maps: vec![],
    })
    .unwrap();

    for (owner, extra) in [
        ("cm-op:2\n", vec![]),
        ("cm-op:2,injected", vec![]),
        ("cm-op:2", vec!["plugin:p:x,crawler-media-claimed".into()]),
        ("cm-op:2", vec!["plugin:p:bad\rtag".into()]),
    ] {
        let mut opts = default_options();
        opts.ownership_tag = owner.into();
        opts.extra_tags = extra;
        assert!(
            dl.submit_verified(&sample_payload(), &opts).is_err(),
            "expected submit_verified error for owner={owner:?}"
        );
    }
}

#[test]
fn rpc_v15_labelless_exposes_task_instance_id_and_deletes_by_numeric_id() {
    let capture = Capture::new();
    *capture.rpc_version.lock() = 15;
    let parsed = parse_verified_torrent(SAMPLE_TORRENT).unwrap();
    *capture.injected_torrents.lock() =
        Some(r#"{"result":"success","arguments":{"torrents":[]}}"#.into());
    *capture.injected_add.lock() = Some(format!(
        r#"{{"result":"success","arguments":{{"torrent-added":{{"id":7,"hashString":"{}"}}}}}}"#,
        parsed.info_hash
    ));
    let (url, _server) = serve(capture.clone(), "/downloads".into());
    let dl = TransmissionDownloader::connect(TransmissionConfig {
        url,
        username: None,
        password: None,
        path_maps: vec![],
    })
    .unwrap();
    assert!(!dl.supports_labels());

    let opts = default_options();
    let res = dl.submit_verified(&sample_payload(), &opts).unwrap();
    assert_eq!(
        res,
        ClientSubmitResult::Added {
            already_owned: false,
            info_hash: parsed.info_hash.clone(),
            receipt: Some(downloader::CreationReceipt {
                endpoint: dl.endpoint(),
                session_id: Some("abc".into()),
                task_instance_id: Some("7".into()),
            }),
        }
    );
    assert_eq!(
        dl.submitted_task_instance_id(&parsed.info_hash, &opts.ownership_tag),
        Some("7".into())
    );

    *capture.injected_torrents.lock() = Some(format!(
        r#"{{"result":"success","arguments":{{"torrents":[{{"id":7,"hashString":"{}","error":0,"status":4}}]}}}}"#,
        parsed.info_hash
    ));
    let q = dl
        .query_task_status(&parsed.info_hash, &opts.ownership_tag)
        .unwrap();
    assert!(q.exists);
    assert_eq!(q.task_instance_id.as_deref(), Some("7"));

    // Replaced task gets a different numeric ID.
    *capture.injected_torrents.lock() = Some(format!(
        r#"{{"result":"success","arguments":{{"torrents":[{{"id":8,"hashString":"{}","error":0,"status":4}}]}}}}"#,
        parsed.info_hash
    ));
    let q_replaced = dl
        .query_task_status(&parsed.info_hash, &opts.ownership_tag)
        .unwrap();
    assert_eq!(q_replaced.task_instance_id.as_deref(), Some("8"));

    // Deleting by instance ID sends numeric id 7 (not the hash string) pinned to session "abc".
    dl.delete_task_instance(&parsed.info_hash, "7", Some("abc"), false)
        .unwrap();
    let rm_body: serde_json::Value = {
        let requests = capture.requests.lock();
        let rm_req = requests
            .iter()
            .rev()
            .find(|r| r.contains("torrent-remove"))
            .unwrap();
        serde_json::from_str(rm_req.split("\r\n\r\n").nth(1).unwrap()).unwrap()
    };
    assert_eq!(rm_body["arguments"]["ids"], serde_json::json!([7]));
    assert_eq!(
        rm_body["arguments"]["delete-local-data"],
        serde_json::json!(false)
    );
}

mod round9_rpc_versions {
    use super::*;
    use std::io::Write;
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct StatefulTxStub {
        addr: std::net::SocketAddr,
        stop: Arc<AtomicBool>,
        torrents: Arc<parking_lot::Mutex<Vec<StubTorrent>>>,
        requests: Arc<parking_lot::Mutex<Vec<serde_json::Value>>>,
        fail_torrent_set: Arc<AtomicBool>,
        force_duplicate_on_add: Arc<AtomicBool>,
    }

    #[derive(Clone, Debug)]
    struct StubTorrent {
        id: i64,
        hash: String,
        labels: Vec<String>,
    }

    impl StatefulTxStub {
        fn start(rpc_version: u64, session_id: &'static str) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let addr = listener.local_addr().unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let torrents: Arc<parking_lot::Mutex<Vec<StubTorrent>>> =
                Arc::new(parking_lot::Mutex::new(Vec::new()));
            let requests: Arc<parking_lot::Mutex<Vec<serde_json::Value>>> =
                Arc::new(parking_lot::Mutex::new(Vec::new()));
            let fail_torrent_set = Arc::new(AtomicBool::new(false));
            let force_duplicate_on_add = Arc::new(AtomicBool::new(false));
            let next_id = Arc::new(std::sync::atomic::AtomicI64::new(1));

            let (st, ts, reqs, fail_set, dup_add) = (
                Arc::clone(&stop),
                Arc::clone(&torrents),
                Arc::clone(&requests),
                Arc::clone(&fail_torrent_set),
                Arc::clone(&force_duplicate_on_add),
            );
            std::thread::spawn(move || {
                while !st.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let raw = match read_http_request(&mut stream) {
                                Ok(raw) => raw,
                                Err(_) => {
                                    let _ = stream.write_all(
                                        b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                                    );
                                    continue;
                                }
                            };
                            let Some((_, body_str)) = raw.split_once("\r\n\r\n") else {
                                let _ = stream.write_all(
                                    b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                                );
                                continue;
                            };
                            let Ok(rpc) = serde_json::from_str::<serde_json::Value>(body_str)
                            else {
                                let _ = stream.write_all(
                                    b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                                );
                                continue;
                            };
                            reqs.lock().push(rpc.clone());
                            let method = rpc["method"].as_str().unwrap_or("");
                            let args = &rpc["arguments"];

                            let resp_body = match method {
                                "session-get" => serde_json::json!({
                                    "result": "success",
                                    "arguments": { "rpc-version": rpc_version, "download-dir": "/downloads" }
                                })
                                .to_string(),
                                "torrent-get" => {
                                    let ids = args["ids"].as_array();
                                    let guard = ts.lock();
                                    let rows: Vec<serde_json::Value> = guard
                                        .iter()
                                        .filter(|t| {
                                            ids.is_none_or(|list| {
                                                list.iter().any(|v| {
                                                    v.as_i64() == Some(t.id)
                                                        || v.as_str().is_some_and(|h| {
                                                            h.eq_ignore_ascii_case(&t.hash)
                                                        })
                                                })
                                            })
                                        })
                                        .map(|t| {
                                            let mut obj = serde_json::json!({
                                                "id": t.id,
                                                "hashString": t.hash,
                                                "error": 0,
                                                "status": 4,
                                            });
                                            if rpc_version >= 16 {
                                                obj["labels"] = serde_json::json!(t.labels);
                                            }
                                            obj
                                        })
                                        .collect();
                                    serde_json::json!({
                                        "result": "success",
                                        "arguments": { "torrents": rows }
                                    })
                                    .to_string()
                                }
                                "torrent-add" => {
                                    let b64 = args["metainfo"].as_str().unwrap_or("");
                                    let bytes = base64::Engine::decode(
                                        &base64::engine::general_purpose::STANDARD,
                                        b64,
                                    )
                                    .unwrap_or_default();
                                    let hash = downloader::torrent_info_hash(&bytes)
                                        .unwrap_or_else(|| "unknown".into());
                                    let mut guard = ts.lock();
                                    if let Some(existing) = guard
                                        .iter()
                                        .find(|t| t.hash.eq_ignore_ascii_case(&hash))
                                        .cloned()
                                    {
                                        serde_json::json!({
                                            "result": "success",
                                            "arguments": {
                                                "torrent-duplicate": {
                                                    "id": existing.id,
                                                    "hashString": existing.hash
                                                }
                                            }
                                        })
                                        .to_string()
                                    } else if dup_add.load(Ordering::SeqCst) {
                                        // Simulate race where external task was added between pre-check and torrent-add.
                                        let id = next_id.fetch_add(1, Ordering::SeqCst);
                                        guard.push(StubTorrent {
                                            id,
                                            hash: hash.clone(),
                                            labels: vec!["keep-foreign".into()],
                                        });
                                        serde_json::json!({
                                            "result": "success",
                                            "arguments": {
                                                "torrent-duplicate": {
                                                    "id": id,
                                                    "hashString": hash
                                                }
                                            }
                                        })
                                        .to_string()
                                    } else {
                                        let id = next_id.fetch_add(1, Ordering::SeqCst);
                                        // Per Transmission RPC spec: RPC 16 ignores `labels` on torrent-add;
                                        // RPC 17+ accepts `labels` on torrent-add.
                                        let labels = if rpc_version >= 17 {
                                            args["labels"]
                                                .as_array()
                                                .into_iter()
                                                .flatten()
                                                .filter_map(|v| v.as_str().map(str::to_string))
                                                .collect()
                                        } else {
                                            Vec::new()
                                        };
                                        guard.push(StubTorrent {
                                            id,
                                            hash: hash.clone(),
                                            labels,
                                        });
                                        serde_json::json!({
                                            "result": "success",
                                            "arguments": {
                                                "torrent-added": {
                                                    "id": id,
                                                    "hashString": hash
                                                }
                                            }
                                        })
                                        .to_string()
                                    }
                                }
                                "torrent-set" => {
                                    if fail_set.load(Ordering::SeqCst) {
                                        serde_json::json!({
                                            "result": "injected torrent-set failure",
                                            "arguments": {}
                                        })
                                        .to_string()
                                    } else {
                                        if rpc_version >= 16
                                            && let Some(new_labels) = args["labels"].as_array()
                                        {
                                            let labels: Vec<String> = new_labels
                                                .iter()
                                                .filter_map(|v| v.as_str().map(str::to_string))
                                                .collect();
                                            let ids = args["ids"].as_array();
                                            let mut guard = ts.lock();
                                            for t in guard.iter_mut() {
                                                let matches = ids.is_none_or(|list| {
                                                    list.iter().any(|v| {
                                                        v.as_i64() == Some(t.id)
                                                            || v.as_str().is_some_and(|h| {
                                                                h.eq_ignore_ascii_case(&t.hash)
                                                            })
                                                    })
                                                });
                                                if matches {
                                                    t.labels = labels.clone();
                                                }
                                            }
                                        }
                                        serde_json::json!({ "result": "success", "arguments": {} })
                                            .to_string()
                                    }
                                }
                                _ => serde_json::json!({ "result": "success", "arguments": {} })
                                    .to_string(),
                            };

                            let http = format!(
                                "HTTP/1.1 200 OK\r\nX-Transmission-Session-Id: {session_id}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                                resp_body.len()
                            );
                            let _ = stream.write_all(http.as_bytes());
                        }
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
                torrents,
                requests,
                fail_torrent_set,
                force_duplicate_on_add,
            }
        }

        fn url(&self) -> String {
            format!("http://{}/transmission/rpc", self.addr)
        }
    }

    impl Drop for StatefulTxStub {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
        }
    }

    fn read_http_request(stream: &mut std::net::TcpStream) -> std::io::Result<String> {
        use std::io::{Error, ErrorKind, Read};
        stream.set_nonblocking(false)?;
        stream.set_read_timeout(Some(std::time::Duration::from_secs(2)))?;
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let mut header_end: Option<usize> = None;
        let mut content_len: usize = 0;
        loop {
            match stream.read(&mut chunk) {
                Ok(0) => {
                    if let Some(end) = header_end
                        && buf.len() >= end + content_len
                    {
                        break;
                    }
                    return Err(Error::new(
                        ErrorKind::UnexpectedEof,
                        "connection closed before full HTTP request",
                    ));
                }
                Ok(n) => {
                    buf.extend_from_slice(&chunk[..n]);
                    if header_end.is_none()
                        && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        header_end = Some(pos + 4);
                        let hdr = std::str::from_utf8(&buf[..pos])
                            .map_err(|e| Error::new(ErrorKind::InvalidData, e))?;
                        for line in hdr.lines() {
                            if let Some((name, val)) = line.split_once(':')
                                && name.trim().eq_ignore_ascii_case("content-length")
                            {
                                content_len = val
                                    .trim()
                                    .parse::<usize>()
                                    .map_err(|e| Error::new(ErrorKind::InvalidData, e))?;
                            }
                        }
                    }
                    if let Some(end) = header_end
                        && buf.len() >= end + content_len
                    {
                        break;
                    }
                }
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            }
        }
        String::from_utf8(buf).map_err(|e| Error::new(ErrorKind::InvalidData, e))
    }

    #[test]
    fn review048a_split_rpc_body() {
        use std::io::Read;
        use std::time::Duration;
        let stub = StatefulTxStub::start(16, "split");
        let mut stream = std::net::TcpStream::connect(stub.addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let body = r#"{"method":"session-get","arguments":{}}"#;
        write!(
            stream,
            "POST /transmission/rpc HTTP/1.1\r\nHost: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            stub.addr, body.len()
        ).unwrap();
        std::thread::sleep(Duration::from_millis(60));
        let write = stream.write_all(body.as_bytes());
        let mut raw = String::new();
        let read = stream.read_to_string(&mut raw);
        let reply = raw.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("{}");
        let json: serde_json::Value = serde_json::from_str(reply).unwrap();
        assert_eq!(
            json["arguments"]["rpc-version"], 16,
            "write={write:?} read={read:?} raw={raw}"
        );
    }

    #[test]
    fn review048a_ctrl_lowercase_and_truncated_rpc_body() {
        use std::io::Read;
        use std::time::Duration;
        let stub = StatefulTxStub::start(16, "split-ctrl");

        // Chunked lowercase `content-length` succeeds.
        let mut s1 = std::net::TcpStream::connect(stub.addr).unwrap();
        s1.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let body = r#"{"method":"session-get","arguments":{}}"#;
        write!(
            s1,
            "POST /transmission/rpc HTTP/1.1\r\nHost: {}\r\ncontent-length: {}\r\nConnection: close\r\n\r\n",
            stub.addr,
            body.len()
        )
        .unwrap();
        std::thread::sleep(Duration::from_millis(40));
        s1.write_all(&body.as_bytes()[..12]).unwrap();
        std::thread::sleep(Duration::from_millis(40));
        s1.write_all(&body.as_bytes()[12..]).unwrap();
        let mut r1 = String::new();
        s1.read_to_string(&mut r1).unwrap();
        assert!(r1.starts_with("HTTP/1.1 200"), "unexpected reply: {r1}");

        // Truncated body returns HTTP 400 cleanly.
        let mut s2 = std::net::TcpStream::connect(stub.addr).unwrap();
        s2.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        write!(
            s2,
            "POST /transmission/rpc HTTP/1.1\r\nHost: {}\r\nContent-Length: 40\r\nConnection: close\r\n\r\n{{\"method\":",
            stub.addr
        )
        .unwrap();
        s2.shutdown(std::net::Shutdown::Write).unwrap();
        let mut r2 = String::new();
        s2.read_to_string(&mut r2).unwrap();
        assert!(r2.starts_with("HTTP/1.1 400"), "expected 400, got: {r2}");
    }

    #[test]
    fn rpc_v16_applies_and_verifies_labels_after_add_and_preserves_duplicate_foreign_labels() {
        let parsed = parse_verified_torrent(SAMPLE_TORRENT).unwrap();

        // 1. RPC 16 normal add: torrent-add ignores labels, torrent-set applies labels on numeric ID.
        let stub16 = StatefulTxStub::start(16, "sess-16");
        let dl16 = TransmissionDownloader::connect(TransmissionConfig {
            url: stub16.url(),
            username: None,
            password: None,
            path_maps: vec![],
        })
        .unwrap();
        assert!(dl16.supports_labels());
        let opts = default_options();
        let res = dl16.submit_verified(&sample_payload(), &opts).unwrap();
        assert!(
            matches!(
                res,
                ClientSubmitResult::Added {
                    already_owned: false,
                    receipt: Some(downloader::CreationReceipt {
                        session_id: Some(ref s),
                        task_instance_id: Some(ref id),
                        ..
                    }),
                    ..
                } if s == "sess-16" && id == "1"
            ),
            "RPC 16 add must succeed with creation receipt: {res:?}"
        );
        let q = dl16
            .query_task_status(&parsed.info_hash, &opts.ownership_tag)
            .unwrap();
        assert!(q.exists);
        assert!(
            q.owned_by_tag,
            "RPC 16 task must carry ownership tag after submit_verified"
        );
        assert_eq!(q.session_id.as_deref(), Some("sess-16"));
        assert_eq!(q.task_instance_id.as_deref(), Some("1"));

        // Verify torrent-set used numeric id [1] rather than hash.
        let set_req = stub16
            .requests
            .lock()
            .iter()
            .find(|r| r["method"] == "torrent-set" && r["arguments"].get("labels").is_some())
            .cloned()
            .expect("RPC 16 must issue torrent-set with labels");
        assert_eq!(set_req["arguments"]["ids"], serde_json::json!([1]));

        // 2. RPC 16 torrent-set failure -> UnknownOutcome preserving CreationReceipt for recovery.
        let stub16_fail = StatefulTxStub::start(16, "sess-16-fail");
        stub16_fail.fail_torrent_set.store(true, Ordering::SeqCst);
        let dl16_fail = TransmissionDownloader::connect(TransmissionConfig {
            url: stub16_fail.url(),
            username: None,
            password: None,
            path_maps: vec![],
        })
        .unwrap();
        let fail_res = dl16_fail.submit_verified(&sample_payload(), &opts).unwrap();
        assert!(
            matches!(
                fail_res,
                ClientSubmitResult::UnknownOutcome {
                    receipt: Some(downloader::CreationReceipt {
                        session_id: Some(ref s),
                        task_instance_id: Some(ref id),
                        ..
                    }),
                    ..
                } if s == "sess-16-fail" && id == "1"
            ),
            "RPC 16 label-write failure must return UnknownOutcome with creation receipt: {fail_res:?}"
        );

        // 3. RPC 16 torrent-duplicate must NOT modify existing foreign task labels.
        let stub16_dup = StatefulTxStub::start(16, "sess-16-dup");
        stub16_dup
            .force_duplicate_on_add
            .store(true, Ordering::SeqCst);
        let dl16_dup = TransmissionDownloader::connect(TransmissionConfig {
            url: stub16_dup.url(),
            username: None,
            password: None,
            path_maps: vec![],
        })
        .unwrap();
        let dup_res = dl16_dup.submit_verified(&sample_payload(), &opts).unwrap();
        assert!(matches!(
            dup_res,
            ClientSubmitResult::ForeignDuplicate { .. }
        ));
        assert_eq!(
            stub16_dup.torrents.lock()[0].labels,
            vec!["keep-foreign".to_string()],
            "RPC 16 torrent-duplicate must leave existing foreign task labels untouched"
        );

        // 4. RPC 17 sets labels directly on torrent-add without needing a separate label torrent-set.
        let stub17 = StatefulTxStub::start(17, "sess-17");
        let dl17 = TransmissionDownloader::connect(TransmissionConfig {
            url: stub17.url(),
            username: None,
            password: None,
            path_maps: vec![],
        })
        .unwrap();
        assert!(dl17.supports_labels());
        let res17 = dl17.submit_verified(&sample_payload(), &opts).unwrap();
        assert!(matches!(
            res17,
            ClientSubmitResult::Added {
                already_owned: false,
                ..
            }
        ));
        let q17 = dl17
            .query_task_status(&parsed.info_hash, &opts.ownership_tag)
            .unwrap();
        assert!(q17.owned_by_tag);
        assert!(
            !stub17
                .requests
                .lock()
                .iter()
                .any(|r| r["method"] == "torrent-set" && r["arguments"].get("labels").is_some()),
            "RPC 17 must set labels in torrent-add directly"
        );

        // 5. RPC 15 has supports_labels=false and sends neither torrent-add labels nor torrent-set labels.
        let stub15 = StatefulTxStub::start(15, "sess-15");
        let dl15 = TransmissionDownloader::connect(TransmissionConfig {
            url: stub15.url(),
            username: None,
            password: None,
            path_maps: vec![],
        })
        .unwrap();
        assert!(!dl15.supports_labels());
        let res15 = dl15.submit_verified(&sample_payload(), &opts).unwrap();
        assert!(matches!(
            res15,
            ClientSubmitResult::Added {
                already_owned: false,
                receipt: Some(downloader::CreationReceipt {
                    session_id: Some(ref s),
                    task_instance_id: Some(ref id),
                    ..
                }),
                ..
            } if s == "sess-15" && id == "1"
        ));
        let add15 = stub15
            .requests
            .lock()
            .iter()
            .find(|r| r["method"] == "torrent-add")
            .cloned()
            .unwrap();
        assert!(add15["arguments"].get("labels").is_none());
    }

    struct SessionSwitchStub {
        addr: std::net::SocketAddr,
        stop: Arc<AtomicBool>,
        active_session: Arc<parking_lot::Mutex<String>>,
        torrents: Arc<parking_lot::Mutex<Vec<StubTorrent>>>,
        remove_calls: Arc<parking_lot::Mutex<Vec<serde_json::Value>>>,
    }

    impl SessionSwitchStub {
        fn start(initial_session: &str) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let addr = listener.local_addr().unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let active_session = Arc::new(parking_lot::Mutex::new(initial_session.to_string()));
            let torrents: Arc<parking_lot::Mutex<Vec<StubTorrent>>> =
                Arc::new(parking_lot::Mutex::new(Vec::new()));
            let remove_calls: Arc<parking_lot::Mutex<Vec<serde_json::Value>>> =
                Arc::new(parking_lot::Mutex::new(Vec::new()));

            let (st, sess, ts, rems) = (
                Arc::clone(&stop),
                Arc::clone(&active_session),
                Arc::clone(&torrents),
                Arc::clone(&remove_calls),
            );
            std::thread::spawn(move || {
                while !st.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let raw = match read_http_request(&mut stream) {
                                Ok(raw) => raw,
                                Err(_) => {
                                    let _ = stream.write_all(
                                        b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                                    );
                                    continue;
                                }
                            };
                            let cur_sess = sess.lock().clone();
                            let sent_sess = raw
                                .lines()
                                .find_map(|l| {
                                    l.strip_prefix("X-Transmission-Session-Id:")
                                        .or_else(|| l.strip_prefix("x-transmission-session-id:"))
                                })
                                .map(str::trim);
                            if sent_sess != Some(cur_sess.as_str()) {
                                let body = "<h1>409: Conflict</h1>";
                                let http = format!(
                                    "HTTP/1.1 409 Conflict\r\nX-Transmission-Session-Id: {cur_sess}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                    body.len()
                                );
                                let _ = stream.write_all(http.as_bytes());
                                continue;
                            }
                            let Some((_, body_str)) = raw.split_once("\r\n\r\n") else {
                                let _ = stream.write_all(
                                    b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                                );
                                continue;
                            };
                            let Ok(rpc) = serde_json::from_str::<serde_json::Value>(body_str)
                            else {
                                let _ = stream.write_all(
                                    b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                                );
                                continue;
                            };
                            let method = rpc["method"].as_str().unwrap_or("");
                            let args = &rpc["arguments"];
                            let resp_body = match method {
                                "session-get" => serde_json::json!({
                                    "result": "success",
                                    "arguments": { "rpc-version": 15 }
                                })
                                .to_string(),
                                "torrent-get" => {
                                    let rows: Vec<serde_json::Value> = ts
                                        .lock()
                                        .iter()
                                        .map(|t| {
                                            serde_json::json!({
                                                "id": t.id,
                                                "hashString": t.hash,
                                                "error": 0,
                                                "status": 4,
                                            })
                                        })
                                        .collect();
                                    serde_json::json!({
                                        "result": "success",
                                        "arguments": { "torrents": rows }
                                    })
                                    .to_string()
                                }
                                "torrent-remove" => {
                                    rems.lock().push(args.clone());
                                    if let Some(ids) = args["ids"].as_array() {
                                        let mut g = ts.lock();
                                        for v in ids {
                                            if let Some(id) = v.as_i64() {
                                                g.retain(|t| t.id != id);
                                            }
                                        }
                                    }
                                    serde_json::json!({ "result": "success", "arguments": {} })
                                        .to_string()
                                }
                                _ => serde_json::json!({ "result": "success", "arguments": {} })
                                    .to_string(),
                            };
                            let http = format!(
                                "HTTP/1.1 200 OK\r\nX-Transmission-Session-Id: {cur_sess}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                                resp_body.len()
                            );
                            let _ = stream.write_all(http.as_bytes());
                        }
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
                active_session,
                torrents,
                remove_calls,
            }
        }

        fn url(&self) -> String {
            format!("http://{}/transmission/rpc", self.addr)
        }
    }

    impl Drop for SessionSwitchStub {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
        }
    }

    #[test]
    fn session_rollover_refuses_stale_numeric_id_delete_and_preserves_new_session_task() {
        let stub = SessionSwitchStub::start("sess-A");
        let hash_a = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string();
        let hash_b = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string();
        stub.torrents.lock().push(StubTorrent {
            id: 7,
            hash: hash_a.clone(),
            labels: vec![],
        });

        let dl = TransmissionDownloader::connect(TransmissionConfig {
            url: stub.url(),
            username: None,
            password: None,
            path_maps: vec![],
        })
        .unwrap();
        let q_a = dl.query_task_status(&hash_a, "cm-op:a").unwrap();
        assert_eq!(q_a.task_instance_id.as_deref(), Some("7"));
        assert_eq!(q_a.session_id.as_deref(), Some("sess-A"));

        // Daemon restarts into Session B where a DIFFERENT torrent reuses numeric ID 7.
        *stub.active_session.lock() = "sess-B".into();
        *stub.torrents.lock() = vec![StubTorrent {
            id: 7,
            hash: hash_b.clone(),
            labels: vec![],
        }];

        // Deleting ID 7 from Session A gets a 409 challenge with sess-B and MUST abort without retrying.
        let err = dl.delete_task_instance(&hash_a, "7", q_a.session_id.as_deref(), false);
        assert!(
            matches!(err, Err(downloader::DownloaderError::PinnedSessionRejected)),
            "instance delete across session rollover must return PinnedSessionRejected instead of retrying on 409, got {err:?}"
        );
        assert_eq!(
            stub.torrents.lock().len(),
            1,
            "Session B task reusing ID 7 must survive stale Session A delete"
        );
        assert_eq!(stub.torrents.lock()[0].hash, hash_b);
        assert!(
            stub.remove_calls.lock().is_empty(),
            "no torrent-remove may execute in Session B for Session A's ID 7"
        );

        // Even after another request refreshed the shared client's cached token to sess-B,
        // deleting with stale sess-A evidence must STILL fail immediately without touching Session B.
        let q_b = dl.query_task_status(&hash_b, "cm-op:b").unwrap();
        assert_eq!(q_b.session_id.as_deref(), Some("sess-B"));
        assert_eq!(q_b.task_instance_id.as_deref(), Some("7"));
        let err_cached = dl.delete_task_instance(&hash_a, "7", q_a.session_id.as_deref(), false);
        assert!(
            matches!(
                err_cached,
                Err(downloader::DownloaderError::PinnedSessionRejected)
            ),
            "stale session evidence must return PinnedSessionRejected even when shared client token is now sess-B, got {err_cached:?}"
        );
        assert!(stub.remove_calls.lock().is_empty());
        assert_eq!(stub.torrents.lock().len(), 1);

        // Positive control: deleting Session B's own verified instance with sess-B succeeds
        // and preserves delete-local-data=false.
        dl.delete_task_instance(&hash_b, "7", q_b.session_id.as_deref(), false)
            .unwrap();
        assert!(stub.torrents.lock().is_empty());
        let calls = stub.remove_calls.lock();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["ids"], serde_json::json!([7]));
        assert_eq!(calls[0]["delete-local-data"], serde_json::json!(false));
    }
}

#[test]
fn transmission_distinguishes_tracker_warnings_and_errors_from_local_errors() {
    let capture = Capture::new();
    let parsed = parse_verified_torrent(SAMPLE_TORRENT).unwrap();
    let opts = default_options();
    let (url, _server) = serve(capture.clone(), "/downloads".into());
    let dl = TransmissionDownloader::connect(TransmissionConfig {
        url,
        username: None,
        password: None,
        path_maps: vec![],
    })
    .unwrap();
    assert!(dl.supports_labels());

    // Tracker warning (1) and tracker error (2) on an owned downloading task (status=4)
    // must NOT be classified as broken or ExistingBroken.
    for tr_err in [1i64, 2i64] {
        *capture.injected_torrents.lock() = Some(format!(
            r#"{{"result":"success","arguments":{{"torrents":[{{"id":1,"hashString":"{}","error":{tr_err},"status":4,"labels":["crawler-media","{}"]}}]}}}}"#,
            parsed.info_hash, opts.ownership_tag
        ));
        let query = dl
            .query_task_status(&parsed.info_hash, &opts.ownership_tag)
            .unwrap();
        assert!(query.exists);
        assert!(query.owned_by_tag);
        assert!(
            !query.broken,
            "tracker error={tr_err} must not mark task broken"
        );
        assert_eq!(query.state.as_deref(), Some("downloading"));

        let submit = dl.submit_verified(&sample_payload(), &opts).unwrap();
        assert_eq!(
            submit,
            ClientSubmitResult::Added {
                already_owned: true,
                info_hash: parsed.info_hash.clone(),
                receipt: Some(downloader::CreationReceipt {
                    endpoint: dl.endpoint(),
                    session_id: Some("abc".into()),
                    task_instance_id: Some("1".into()),
                }),
            },
            "owned task with tracker error={tr_err} must stay reusable, not ExistingBroken"
        );
    }

    // Local error (3) on an owned task IS broken -> ExistingBroken & broken=true.
    *capture.injected_torrents.lock() = Some(format!(
        r#"{{"result":"success","arguments":{{"torrents":[{{"id":1,"hashString":"{}","error":3,"status":4,"labels":["crawler-media","{}"]}}]}}}}"#,
        parsed.info_hash, opts.ownership_tag
    ));
    let local_q = dl
        .query_task_status(&parsed.info_hash, &opts.ownership_tag)
        .unwrap();
    assert!(local_q.broken, "local error=3 must set broken=true");
    assert_eq!(
        dl.submit_verified(&sample_payload(), &opts).unwrap(),
        ClientSubmitResult::ExistingBroken {
            info_hash: parsed.info_hash.clone(),
        }
    );

    // Foreign tasks with error=1/2/3 must remain ForeignDuplicate and never be claimed.
    for tr_err in [1i64, 2i64, 3i64] {
        *capture.injected_torrents.lock() = Some(format!(
            r#"{{"result":"success","arguments":{{"torrents":[{{"id":1,"hashString":"{}","error":{tr_err},"status":4,"labels":["other"]}}]}}}}"#,
            parsed.info_hash
        ));
        assert_eq!(
            dl.submit_verified(&sample_payload(), &opts).unwrap(),
            ClientSubmitResult::ForeignDuplicate {
                info_hash: parsed.info_hash.clone(),
            }
        );
    }

    // RPC 15 (labelless): verified receipt query sees broken=false for error=1/2 and broken=true for error=3.
    let cap_v15 = Capture::new();
    *cap_v15.rpc_version.lock() = 15;
    let (url_v15, _srv_v15) = serve(cap_v15.clone(), "/downloads".into());
    let dl_v15 = TransmissionDownloader::connect(TransmissionConfig {
        url: url_v15,
        username: None,
        password: None,
        path_maps: vec![],
    })
    .unwrap();
    assert!(!dl_v15.supports_labels());
    for tr_err in [1i64, 2i64] {
        *cap_v15.injected_torrents.lock() = Some(format!(
            r#"{{"result":"success","arguments":{{"torrents":[{{"id":7,"hashString":"{}","error":{tr_err},"status":4}}]}}}}"#,
            parsed.info_hash
        ));
        let q = dl_v15
            .query_task_status(&parsed.info_hash, &opts.ownership_tag)
            .unwrap();
        assert!(q.exists);
        assert!(
            !q.broken,
            "RPC 15 tracker error={tr_err} must not be broken"
        );
        assert_eq!(q.task_instance_id.as_deref(), Some("7"));
        assert_eq!(q.session_id.as_deref(), Some("abc"));
        assert_eq!(
            dl_v15.submit_verified(&sample_payload(), &opts).unwrap(),
            ClientSubmitResult::ForeignDuplicate {
                info_hash: parsed.info_hash.clone(),
            }
        );
    }
    *cap_v15.injected_torrents.lock() = Some(format!(
        r#"{{"result":"success","arguments":{{"torrents":[{{"id":7,"hashString":"{}","error":3,"status":4}}]}}}}"#,
        parsed.info_hash
    ));
    assert!(
        dl_v15
            .query_task_status(&parsed.info_hash, &opts.ownership_tag)
            .unwrap()
            .broken
    );
    assert_eq!(
        dl_v15.submit_verified(&sample_payload(), &opts).unwrap(),
        ClientSubmitResult::ExistingBroken {
            info_hash: parsed.info_hash,
        }
    );
}

mod targeted_lookup {
    use super::*;

    #[test]
    fn transmission_malformed_targeted_lookup_is_not_authoritative_absence() {
        let capture = Capture::new();
        let (url, _server) = serve(capture.clone(), "/downloads".into());
        let dl = TransmissionDownloader::connect(TransmissionConfig {
            url,
            username: None,
            password: None,
            path_maps: vec![],
        })
        .unwrap();
        let payload = sample_payload();
        let expected = payload.info_hash();
        let options = default_options();
        for malformed in [
            serde_json::json!({}),
            serde_json::json!({"torrents": {}}),
            serde_json::json!({"torrents": [{"id": 4, "status": 6}]}),
            serde_json::json!({"torrents": [{"id": 5, "hashString": "ffffffffffffffffffffffffffffffffffffffff"}]}),
            serde_json::json!({"torrents": [{"id": 4, "hashString": expected}, {"id": 5, "hashString": expected}]}),
            serde_json::json!({"torrents": [{"id": 4, "hashString": expected}, {"id": 5}]}),
        ] {
            *capture.injected_torrents.lock() =
                Some(serde_json::json!({"result":"success", "arguments":malformed}).to_string());
            assert!(
                dl.query_task_status(expected, &options.ownership_tag)
                    .is_err(),
                "malformed or ambiguous lookup must preserve unknown status: {malformed}"
            );
            assert!(
                dl.submit_verified(&payload, &options).is_err(),
                "an inconclusive lookup cannot authorize a fresh submission"
            );
        }
        assert!(
            !capture
                .methods
                .lock()
                .iter()
                .any(|method| method == "torrent-add")
        );

        *capture.injected_torrents.lock() =
            Some(r#"{"result":"success","arguments":{"torrents":[]}}"#.into());
        assert!(
            !dl.query_task_status(expected, &options.ownership_tag)
                .unwrap()
                .exists
        );
        *capture.injected_torrents.lock() = None;
        let live = dl
            .query_task_status(expected, &options.ownership_tag)
            .unwrap();
        assert!(
            live.exists && live.owned_by_tag,
            "normal lookup must still prove ownership"
        );
        assert_eq!(live.task_instance_id.as_deref(), Some("1"));
    }
}

mod owned_reuse {
    use super::*;

    #[derive(Clone, Copy)]
    enum RequestedEffect {
        Label,
        Resume,
    }

    impl RequestedEffect {
        fn method(self) -> &'static str {
            match self {
                Self::Label => "torrent-set",
                Self::Resume => "torrent-start",
            }
        }
    }

    #[derive(Debug)]
    struct Mutation {
        method: String,
        session: String,
        ids: serde_json::Value,
        labels: serde_json::Value,
        applied: bool,
    }

    fn reuse_with_optional_session_rollover(effect: RequestedEffect, rollover: bool) {
        use serde_json::{Value, json};
        let payload = sample_payload();
        let hash = payload.info_hash().to_owned();
        let mut options = default_options();
        if matches!(effect, RequestedEffect::Label) {
            options.extra_tags.push("plugin:fixture:label".into());
        }
        let owned_tag = options.ownership_tag.clone();
        let mutations = Arc::new(Mutex::new(Vec::new()));
        let received = mutations.clone();
        let replaced = Mutex::new(false);
        let fake = FakeServer::start(move |request, stream| {
            let rpc: Value = serde_json::from_slice(&request.body).unwrap();
            let method = rpc["method"].as_str().unwrap();
            let mut replaced = replaced.lock();
            let session = if *replaced { "replacement" } else { "original" };
            let mut status = "200 OK";
            let mut result = "success";
            let arguments = match method {
                "session-get" => json!({ "rpc-version": 17 }),
                "torrent-get" => {
                    let row = json!({
                        "id": if *replaced { 18 } else { 17 },
                        "hashString": hash,
                        "error": 0,
                        "status": if matches!(effect, RequestedEffect::Resume) { 0 } else { 6 },
                        "labels": if *replaced { vec!["foreign"] } else { vec!["crawler-media", &owned_tag] },
                    });
                    // The discovery response identifies the original task. From
                    // the moment it leaves, the replacement is on a new session.
                    *replaced |= rollover;
                    json!({ "torrents": [row] })
                }
                "torrent-set" | "torrent-start" => {
                    let token = request
                        .raw
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("X-Transmission-Session-Id")
                                .then(|| value.trim())
                        })
                        .unwrap_or("");
                    let ids = rpc["arguments"]["ids"].clone();
                    let targeted = ids.as_array().is_some_and(|ids| {
                        ids.iter().any(|value| {
                            value.as_i64() == Some(if *replaced { 18 } else { 17 })
                                || value.as_str() == Some(&hash)
                        })
                    });
                    received.lock().push(Mutation {
                        method: method.to_owned(),
                        session: token.to_owned(),
                        ids,
                        labels: rpc["arguments"]["labels"].clone(),
                        applied: token == session && targeted,
                    });
                    if token != session {
                        status = "409 Conflict";
                    }
                    json!({})
                }
                _ => {
                    result = "unexpected method";
                    json!({})
                }
            };
            let body = json!({ "result": result, "arguments": arguments }).to_string();
            write!(
                stream,
                "HTTP/1.1 {status}\r\nX-Transmission-Session-Id: {session}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len(),
            ).unwrap();
        });
        let client = TransmissionDownloader::connect(TransmissionConfig {
            url: format!("{}/transmission/rpc", fake.url()),
            username: None,
            password: None,
            path_maps: vec![],
        })
        .unwrap();
        let result = client.submit_verified(&payload, &options);
        if rollover {
            assert!(
                result.is_err(),
                "rollover may not acknowledge reuse of a changed task: {result:?}"
            );
        } else {
            let ClientSubmitResult::Added {
                already_owned: true,
                receipt: Some(receipt),
                ..
            } = result.unwrap()
            else {
                panic!("unreplaced existing task should perform requested effect with its receipt");
            };
            assert_eq!(receipt.endpoint, client.endpoint());
            assert_eq!(receipt.session_id.as_deref(), Some("original"));
            assert_eq!(receipt.task_instance_id.as_deref(), Some("17"));
        }
        let attempts = mutations.lock();
        assert_eq!(
            attempts.len(),
            1,
            "no hash retry in a new session: {attempts:?}"
        );
        assert_eq!(attempts[0].method, effect.method());
        assert_eq!(attempts[0].session, "original");
        assert_eq!(attempts[0].ids, json!([17]));
        assert_eq!(attempts[0].applied, !rollover);
        if matches!(effect, RequestedEffect::Label) {
            let labels = attempts[0]
                .labels
                .as_array()
                .expect("label update arguments");
            for required in [
                downloader::TASK_TAG,
                options.ownership_tag.as_str(),
                "plugin:fixture:label",
            ] {
                assert!(
                    labels.iter().any(|label| label.as_str() == Some(required)),
                    "label merge must preserve and add the requested labels: {labels:?}"
                );
            }
        }
    }

    #[test]
    fn transmission_owned_reuse_label_update_pins_the_original_session() {
        reuse_with_optional_session_rollover(RequestedEffect::Label, true);
        reuse_with_optional_session_rollover(RequestedEffect::Label, false);
    }

    #[test]
    fn transmission_owned_reuse_resume_pins_the_original_session() {
        reuse_with_optional_session_rollover(RequestedEffect::Resume, true);
        reuse_with_optional_session_rollover(RequestedEffect::Resume, false);
    }
}
