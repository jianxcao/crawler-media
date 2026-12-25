use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};

use super::*;

#[path = "delivery_tests/qbit_collection.rs"]
mod qbit_collection;
#[path = "delivery_tests/transmission_collection.rs"]
mod transmission_collection;

const TRANSFER_OWNER: &str = "cm-op:fixture-transfer";

fn read_stub_request(stream: &mut TcpStream) -> Option<(String, Vec<u8>)> {
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(2)))
        .ok()?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    let path = line.split_whitespace().nth(1)?.to_owned();
    let mut length = 0;
    loop {
        line.clear();
        if reader.read_line(&mut line).ok()? == 0 {
            return None;
        }
        if line.trim().is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("Content-Length")
        {
            length = value.trim().parse::<usize>().ok()?;
        }
    }
    if length > 4096 {
        return None;
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).ok()?;
    Some((path, body))
}

fn start_stub_server(kind: &'static str, hash: &'static str) -> (String, Arc<AtomicBool>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_c = stop.clone();
    std::thread::spawn(move || {
        while !stop_c.load(Ordering::Relaxed) {
            let Ok((mut stream, _)) = listener.accept() else {
                std::thread::sleep(std::time::Duration::from_millis(2));
                continue;
            };
            let _ = stream.set_nonblocking(false);
            let Some((path, body)) = read_stub_request(&mut stream) else {
                continue;
            };
            let (ct, resp_body, extra) = if kind == "qbittorrent" {
                if path.starts_with("/api/v2/auth/login") {
                    ("text/plain", "Ok.".to_string(), "Set-Cookie: SID=t\r\n")
                } else if path.starts_with("/api/v2/torrents/info") {
                    (
                        "application/json",
                        serde_json::json!([{
                            "hash": hash, "name": "Ep", "progress": 1.0,
                            "state": "uploading", "save_path": "/downloads",
                            "content_path": "/downloads/Episode.mkv", "tags": "crawler-media",
                        }])
                        .to_string(),
                        "",
                    )
                } else {
                    (
                        "application/json",
                        serde_json::json!([{"name": "Episode.mkv", "size": 1000, "progress": 1.0}])
                            .to_string(),
                        "",
                    )
                }
            } else {
                let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
                let args = match request["method"].as_str() {
                    Some("session-get") => {
                        serde_json::json!({"rpc-version": 17, "download-dir": "/downloads"})
                    }
                    Some("torrent-get") => serde_json::json!({"torrents": [{
                        "id": 7, "hashString": hash, "name": "Ep", "percentDone": 1.0,
                        "sizeWhenDone": 1000, "downloadDir": "/downloads",
                        "labels": ["crawler-media", TRANSFER_OWNER],
                        "files": [{"name": "Episode.mkv", "length": 1000, "bytesCompleted": 1000}],
                        "fileStats": [{"wanted": true, "bytesCompleted": 1000}],
                    }]}),
                    _ => {
                        let _ = write!(
                            stream,
                            "HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        );
                        continue;
                    }
                };
                (
                    "application/json",
                    serde_json::json!({"result": "success", "arguments": args}).to_string(),
                    "X-Transmission-Session-Id: s1\r\n",
                )
            };
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                resp_body.len()
            );
        }
    });
    let url = if kind == "transmission" {
        format!("http://{addr}/transmission/rpc")
    } else {
        format!("http://{addr}")
    };
    (url, stop)
}

#[test]
fn nondefault_downloader_row_ignores_startup_env_path_maps() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let store = Arc::new(crate::Store::open(dir.path().join("data")).unwrap());
    let vol_a = dir.path().join("vol-a");
    let vol_c = dir.path().join("vol-c");
    std::fs::create_dir_all(&vol_a).unwrap();
    std::fs::create_dir_all(&vol_c).unwrap();
    let env = DownloaderEnv {
        qb_path_maps: vec![downloader::PathMap::new("/downloads", vol_a.clone())],
        tr_path_maps: vec![downloader::PathMap::new("/downloads", vol_a.clone())],
        ..Default::default()
    };
    let default_dl: Arc<dyn Downloader> = Arc::new(
        crate::dynamic_downloader::DynamicDownloader::new(store.clone(), env, dir.path()),
    );
    let hash = "2525252525252525252525252525252525252525";
    let torrent = Torrent {
        site_id: domain::SiteId::new(),
        title: "Ep".into(),
        enclosure: format!("magnet:?xt=urn:btih:{hash}"),
        size_bytes: None,
        seeders: None,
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
    };
    for kind in ["qbittorrent", "transmission"] {
        let (url_def, stop_def) = start_stub_server(kind, hash);
        let (url_other, stop_other) = start_stub_server(kind, hash);
        let id_def = DownloaderId::new();
        let id_other = DownloaderId::new();
        for (id, url, is_default, mapped) in [
            (id_def, url_def, true, dir.path().join("ignored-db-vol")),
            (id_other, url_other, false, vol_c.clone()),
        ] {
            store
                .insert_downloader(&store::DownloaderRow {
                    id,
                    name: format!("R25-{kind}-{is_default}"),
                    kind: kind.into(),
                    url,
                    username: Some("admin".into()),
                    password: Some("secret".into()),
                    api_key: None,
                    category: None,
                    path_maps: vec![downloader::PathMap::new("/downloads", mapped)],
                    is_default,
                    enabled: true,
                })
                .unwrap();
        }
        let other_client = client_for_store_id(&store, &default_dl, Some(id_other)).unwrap();
        assert_eq!(
            other_client.path_maps(),
            Some(vec![downloader::PathMap::new("/downloads", vol_c.clone())].as_slice()),
        );
        assert_eq!(
            other_client.completed_files(&torrent).unwrap(),
            vec![vol_c.join("Episode.mkv")],
            "non-default {kind} completed_files must use its own volume"
        );
        let def_client = frozen_client_for_store_id(&store, &default_dl, Some(id_def)).unwrap();
        assert_eq!(
            def_client.path_maps(),
            Some(vec![downloader::PathMap::new("/downloads", vol_a.clone())].as_slice()),
        );
        assert_eq!(
            def_client.completed_files(&torrent).unwrap(),
            vec![vol_a.join("Episode.mkv")],
            "default {kind} completed_files must use startup env volume"
        );
        stop_def.store(true, Ordering::Relaxed);
        stop_other.store(true, Ordering::Relaxed);
        store.delete_downloader(id_other).unwrap();
        store.delete_downloader(id_def).unwrap();
    }
}
