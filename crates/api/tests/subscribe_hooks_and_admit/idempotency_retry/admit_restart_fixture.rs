use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use api::{ApiState, Store, router};
use domain::{DownloaderId, SubscribeId};
use downloader::MemoryDownloader;
use indexer::RegistrySnapshot;
use serde_json::json;

use super::super::super::plugin_http_support::{HttpEnv, TOKEN};
use super::SwitchableFetcher;

pub(super) struct AdmitTxState {
    pub(super) torrents: Vec<(i64, String, Vec<String>)>,
    pub(super) pause_after_add: bool,
    pub(super) add_entered: Arc<AtomicBool>,
    pub(super) release_add: Arc<AtomicBool>,
    pub(super) reject_add: bool,
}

pub(super) struct LoopbackTx {
    pub(super) addr: SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl LoopbackTx {
    pub(super) fn url(&self) -> String {
        format!("http://{}/transmission/rpc", self.addr)
    }
}

impl Drop for LoopbackTx {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

pub(super) fn start_admit_tx(
    expected_hash: String,
    pause_after_add: bool,
) -> (LoopbackTx, Arc<Mutex<AdmitTxState>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_c = stop.clone();
    let state = Arc::new(Mutex::new(AdmitTxState {
        torrents: Vec::new(),
        pause_after_add,
        add_entered: Arc::new(AtomicBool::new(false)),
        release_add: Arc::new(AtomicBool::new(false)),
        reject_add: false,
    }));
    let st_c = state.clone();
    let handle = std::thread::spawn(move || {
        while !stop_c.load(Ordering::Acquire) {
            let Ok((mut stream, _)) = listener.accept() else {
                std::thread::sleep(std::time::Duration::from_millis(5));
                continue;
            };
            let st_h = st_c.clone();
            let hash_h = expected_hash.clone();
            std::thread::spawn(move || {
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
                let mut raw = Vec::new();
                let mut buf = [0u8; 4096];
                let mut header_end = None;
                let mut content_len = 0usize;
                while let Ok(n) = stream.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&buf[..n]);
                    if header_end.is_none()
                        && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        header_end = Some(pos + 4);
                        let hdr = String::from_utf8_lossy(&raw[..pos]);
                        for line in hdr.lines() {
                            if let Some(v) = line
                                .strip_prefix("Content-Length:")
                                .or_else(|| line.strip_prefix("content-length:"))
                            {
                                content_len = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                    if let Some(he) = header_end
                        && raw.len() >= he + content_len
                    {
                        break;
                    }
                }
                let body_str = header_end
                    .map(|he| String::from_utf8_lossy(&raw[he..]).into_owned())
                    .unwrap_or_default();
                let resp_body = if body_str.contains("session-get") {
                    r#"{"result":"success","arguments":{"rpc-version":17,"version":"4.0.6"}}"#
                        .to_string()
                } else if body_str.contains("torrent-add") {
                    let parsed: serde_json::Value =
                        serde_json::from_str(&body_str).unwrap_or_default();
                    let labels: Vec<String> = parsed["arguments"]["labels"]
                        .as_array()
                        .map(|a| {
                            a.iter()
                                .filter_map(|v| v.as_str().map(str::to_string))
                                .collect()
                        })
                        .unwrap_or_default();
                    let (pause, reject, release, id) = {
                        let mut g = st_h.lock().unwrap();
                        if g.reject_add {
                            (false, true, g.release_add.clone(), 0)
                        } else {
                            let id = (g.torrents.len() as i64) + 1;
                            g.torrents.push((id, hash_h.clone(), labels));
                            g.add_entered.store(true, Ordering::SeqCst);
                            (g.pause_after_add, false, g.release_add.clone(), id)
                        }
                    };
                    if reject {
                        r#"{"result":"invalid or corrupt torrent file","arguments":{}}"#.to_string()
                    } else {
                        if pause {
                            let deadline =
                                std::time::Instant::now() + std::time::Duration::from_secs(10);
                            while !release.load(Ordering::SeqCst)
                                && std::time::Instant::now() < deadline
                            {
                                std::thread::sleep(std::time::Duration::from_millis(10));
                            }
                        }
                        json!({
                            "result": "success",
                            "arguments": { "torrent-added": { "id": id, "hashString": hash_h } }
                        })
                        .to_string()
                    }
                } else if body_str.contains("torrent-get") {
                    let g = st_h.lock().unwrap();
                    let list: Vec<_> = g
                        .torrents
                        .iter()
                        .map(|(id, h, labels)| {
                            json!({
                                "id": id,
                                "hashString": h,
                                "name": "The.Matrix.1999.1080p.BluRay.x264",
                                "status": 4,
                                "error": 0,
                                "percentDone": 0.5,
                                "totalSize": 4096,
                                "downloadedEver": 2048,
                                "uploadedEver": 0,
                                "rateDownload": 0,
                                "rateUpload": 0,
                                "labels": labels,
                            })
                        })
                        .collect();
                    json!({ "result": "success", "arguments": { "torrents": list } }).to_string()
                } else {
                    r#"{"result":"success","arguments":{}}"#.to_string()
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nX-Transmission-Session-Id: sess-admit\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                    resp_body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            });
        }
    });
    (
        LoopbackTx {
            addr,
            stop,
            handle: Some(handle),
        },
        state,
    )
}

pub(super) fn snapshot_sqlite_dir(src: &Path, dst: &Path) {
    std::fs::create_dir_all(dst).unwrap();
    for entry in std::fs::read_dir(src).unwrap() {
        let p = entry.unwrap().path();
        if p.extension().and_then(|e| e.to_str()) == Some("db") {
            let dst_db = dst.join(p.file_name().unwrap());
            let conn = rusqlite::Connection::open(&p).unwrap();
            conn.busy_timeout(std::time::Duration::from_secs(5))
                .unwrap();
            conn.execute("VACUUM INTO ?1", [dst_db.to_str().unwrap()])
                .unwrap();
        }
    }
}

pub(super) fn open_admit_env_on_dir(
    data_dir: &Path,
    fetcher: Arc<SwitchableFetcher>,
    policy: net_guard::TargetPolicy,
) -> HttpEnv {
    let store = Arc::new(Store::open(data_dir).unwrap());
    let dl = Arc::new(MemoryDownloader::new(
        tempfile::tempdir_in("/tmp").unwrap().keep(),
    ));
    let state = ApiState::new_arc(
        store,
        TOKEN.into(),
        RegistrySnapshot::builtin().unwrap(),
        fetcher,
        dl,
    )
    .unwrap()
    .with_plugin_http_policy_override(policy);
    let app = router(state.clone());
    HttpEnv {
        _dir: tempfile::tempdir_in("/tmp").unwrap(),
        app,
        state,
        member_token: String::new(),
    }
}

pub(super) struct SubMutatingMemDownloader {
    pub(super) inner: Arc<MemoryDownloader>,
    pub(super) on_add: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl SubMutatingMemDownloader {
    pub(super) fn new(stage_dir: std::path::PathBuf) -> Self {
        Self {
            inner: Arc::new(MemoryDownloader::new(stage_dir)),
            on_add: Mutex::new(None),
        }
    }
}

impl downloader::Downloader for SubMutatingMemDownloader {
    fn submit_verified(
        &self,
        payload: &downloader::SubmitPayload,
        opts: &downloader::SubmitOptions,
    ) -> Result<downloader::ClientSubmitResult, downloader::DownloaderError> {
        let receipt = self.inner.submit_verified(payload, opts)?;
        if let Some(cb) = self.on_add.lock().unwrap().take() {
            cb();
        }
        Ok(receipt)
    }

    fn completed_files(
        &self,
        torrent: &domain::Torrent,
    ) -> Result<Vec<std::path::PathBuf>, downloader::DownloaderError> {
        self.inner.completed_files(torrent)
    }

    fn task_snapshots(&self) -> Result<Vec<downloader::TaskSnapshot>, downloader::DownloaderError> {
        self.inner.task_snapshots()
    }

    fn query_task_status(
        &self,
        info_hash: &str,
        ownership_tag: &str,
    ) -> Result<downloader::ClientTaskQuery, downloader::DownloaderError> {
        self.inner.query_task_status(info_hash, ownership_tag)
    }

    fn delete_task(
        &self,
        info_hash: &str,
        delete_files: bool,
    ) -> Result<(), downloader::DownloaderError> {
        self.inner.delete_task(info_hash, delete_files)
    }

    fn delete_task_instance(
        &self,
        info_hash: &str,
        task_instance_id: &str,
        session_id: Option<&str>,
        delete_files: bool,
    ) -> Result<(), downloader::DownloaderError> {
        self.inner
            .delete_task_instance(info_hash, task_instance_id, session_id, delete_files)
    }

    fn remove(
        &self,
        torrent: &domain::Torrent,
        delete_files: bool,
    ) -> Result<(), downloader::DownloaderError> {
        self.inner.remove(torrent, delete_files)
    }

    fn remove_owned(
        &self,
        torrent: &domain::Torrent,
        delete_files: bool,
    ) -> Result<(), downloader::DownloaderError> {
        self.inner.remove_owned(torrent, delete_files)
    }

    fn supports_labels(&self) -> bool {
        self.inner.supports_labels()
    }

    fn endpoint(&self) -> Option<String> {
        self.inner.endpoint()
    }
}

pub(super) fn open_admit_env_with_dl(
    dir: &Path,
    fetcher: Arc<SwitchableFetcher>,
    dl: Arc<dyn downloader::Downloader>,
    policy: net_guard::TargetPolicy,
) -> HttpEnv {
    let store = Arc::new(Store::open(dir).unwrap());
    let state = ApiState::new_arc(
        store,
        TOKEN.into(),
        RegistrySnapshot::builtin().unwrap(),
        fetcher,
        dl,
    )
    .unwrap()
    .with_plugin_http_policy_override(policy);
    let app = router(state.clone());
    HttpEnv {
        _dir: tempfile::tempdir_in("/tmp").unwrap(),
        app,
        state,
        member_token: String::new(),
    }
}

pub(super) fn read_pending_meta(
    store: &Store,
    sub_id: SubscribeId,
    enc: &str,
) -> Option<(String, i64, Option<String>, Option<String>)> {
    store
        .with_writer(store::Db::Subscribe, |conn| {
            use rusqlite::OptionalExtension;
            conn.query_row(
                "SELECT state, submitted_at, info_hash, operation_id FROM pending_downloads
                 WHERE subscribe_id = ?1 AND enclosure = ?2",
                rusqlite::params![sub_id.to_string(), enc],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()
            .map_err(Into::into)
        })
        .unwrap()
}

pub(super) fn bind_sub_to_tx(store: &Store, sub_id: SubscribeId, tx_url: &str) -> DownloaderId {
    let dl_id = DownloaderId::new();
    store
        .insert_downloader(&store::DownloaderRow {
            id: dl_id,
            name: "AdmitTx".into(),
            kind: "transmission".into(),
            url: tx_url.into(),
            username: None,
            password: None,
            api_key: None,
            category: None,
            path_maps: vec![],
            is_default: false,
            enabled: true,
        })
        .unwrap();
    let mut sub = store.get_subscribe(sub_id).unwrap().unwrap();
    sub.downloader_id = Some(dl_id);
    store.update_subscribe(&sub).unwrap();
    dl_id
}

pub(super) fn seed_rejected_pending_row(
    store: &Store,
    sub_id: SubscribeId,
    dl_id: DownloaderId,
    enc: &str,
    title: &str,
    op_a: &str,
    hash_a: &str,
) {
    let pending = store::PendingDownload {
        torrent: domain::Torrent {
            site_id: domain::SiteId::new(),
            title: title.into(),
            enclosure: enc.into(),
            size_bytes: Some(4096),
            seeders: Some(1),
            free: false,
            free_2x: false,
            free_until: None,
            hr: None,
            imdb_id: None,
            id: None,
            leechers: None,
            snatched: None,
            upload_time: None,
            detail_url: None,
            category: None,
            poster_url: None,
        },
        release_override: None,
        downloader_id: Some(dl_id),
        submitted_at: Some(1_700_000_000),
    };
    store
        .record_pending_submission(sub_id, 50, &pending)
        .unwrap();
    store
        .with_writer(store::Db::Subscribe, |conn| {
            conn.execute(
                "UPDATE pending_downloads
                 SET state = 'rejected', info_hash = ?3, operation_id = ?4
                 WHERE subscribe_id = ?1 AND enclosure = ?2",
                rusqlite::params![sub_id.to_string(), enc, hash_a, op_a],
            )?;
            Ok(())
        })
        .unwrap();
}
