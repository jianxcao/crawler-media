#[path = "test_submitter/mod.rs"]
mod test_submitter;

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::thread;

use domain::SubscribeFacts;
use domain::{
    AtomRule, Coverage, FetchMode, Filter, FilterAtom, FilterId, Media, MediaId, MediaKind, SiteId,
    Subscribe, SubscribeId, Torrent, UserId,
};
use downloader::{QbitConfig, QbitDownloader};
use library::TransferMode;
use subscribe::{RunInput, run};

fn read_request(stream: &mut TcpStream) -> String {
    let mut request = Vec::new();
    let mut expected = None;
    loop {
        let mut buf = [0u8; 4096];
        let n = stream.read(&mut buf).unwrap_or(0);
        if n == 0 {
            break;
        }
        request.extend_from_slice(&buf[..n]);
        if expected.is_none()
            && let Some(header_end) = request.windows(4).position(|w| w == b"\r\n\r\n")
        {
            let headers = String::from_utf8_lossy(&request[..header_end]);
            let content_length = headers.lines().find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())
                    .flatten()
            });
            expected = Some(header_end + 4 + content_length.unwrap_or(0));
        }
        if expected.is_some_and(|length| request.len() >= length) {
            break;
        }
    }
    String::from_utf8_lossy(&request).into_owned()
}

fn serve_qbit(save_path: String) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
            let request = read_request(&mut stream);
            let (body, cookie) = if request.starts_with("POST /api/v2/auth/login") {
                ("Ok.".to_string(), "Set-Cookie: SID=test; HttpOnly\r\n")
            } else if request.starts_with("POST /api/v2/torrents/add") {
                ("Ok.".to_string(), "")
            } else if request.contains("/api/v2/torrents/info") {
                let tag = downloader::ownership_tag("https://pt.example/download.php?id=1");
                (
                    format!(
                        r#"[{{"hash":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","name":"The.Matrix.1999.2160p.BluRay.x265-GROUP","size":1000,"progress":1.0,"save_path":"{save_path}","tags":"crawler-media,{tag}"}}]"#
                    ),
                    "",
                )
            } else if request.contains("/api/v2/torrents/files") {
                (
                    r#"[{"name":"finished.mkv","progress":1.0}]"#.to_string(),
                    "",
                )
            } else {
                ("[]".to_string(), "")
            };
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n{cookie}\r\n{body}",
                body.len(),
            );
            stream.write_all(response.as_bytes()).unwrap();
        }
    });
    format!("http://{addr}")
}

#[test]
fn finished_qbittorrent_task_transfers_into_library_ledger() {
    let tmp = tempfile::tempdir().unwrap();
    let finished = tmp.path().join("downloads/finished.mkv");
    std::fs::create_dir_all(finished.parent().unwrap()).unwrap();
    std::fs::write(
        &finished,
        r#"{"resolution":"2160p","codec":"hevc","hdr":"hdr10"}"#,
    )
    .unwrap();
    let qbit = QbitDownloader::connect(QbitConfig {
        url: serve_qbit(
            finished
                .parent()
                .unwrap()
                .display()
                .to_string()
                .replace('\\', "/"),
        ),
        username: "admin".into(),
        password: "pass".into(),
        api_key: None,
        category: Some("crawler-media".into()),
        path_maps: vec![],
    })
    .unwrap();
    let media = Media {
        id: MediaId::new(),
        kind: MediaKind::Movie,
        title: "The Matrix".into(),
        year: None,
        original_title: None,
        aliases: Vec::new(),
        tmdb_id: None,
        douban_id: None,
        tvdb_id: None,
        bangumi_id: None,
        anilist_id: None,
    };
    let filter = Filter {
        id: FilterId::new(),
        name: "uhd".into(),
        atoms: vec![
            FilterAtom {
                priority: 100,
                rule: AtomRule::Resolution("2160p".into()),
                exclude: false,
            },
            FilterAtom {
                priority: 50,
                rule: AtomRule::Resolution("1080p".into()),
                exclude: false,
            },
        ],
        keep_old_versions: false,
    };
    let subscribe = Subscribe {
        id: SubscribeId::new(),
        user_id: UserId::new(),
        media_id: media.id,
        coverage: Coverage::Movie,
        fetch_mode: FetchMode::Search,
        filter_id: filter.id,
        wash_cut: false,
        keep_old_versions: false,
        wash_cut_filter_id: None,
        full_season_pack: false,
        downloader_id: None,
        library_id: None,
        tracking_state: "active".into(),
        follow_future: false,
        search_interval_secs: 1800,
    };
    let torrent = Torrent {
        site_id: SiteId::new(),
        title: "The.Matrix.1999.2160p.BluRay.x265-GROUP".into(),
        enclosure: "https://pt.example/download.php?id=1".into(),
        size_bytes: Some(1000),
        seeders: Some(1),
        free: true,
        hr: Some(false),
        imdb_id: None,
        id: None,
        leechers: None,
        snatched: None,
        upload_time: None,
        detail_url: None,
        category: None,
        poster_url: None,
        free_2x: false,
        free_until: None,
    };
    let library_root = tmp.path().join("library");

    let outcome = run(RunInput {
        subscribe: &subscribe,
        media: &media,
        filter: &filter,
        wash_filter: None,
        torrents: vec![torrent],
        search_keywords: vec![],
        facts: SubscribeFacts::default(),
        downloader: &qbit,
        library_root: &library_root,
        library_id: Some(domain::LibraryId::new()),
        root_id: Some("test-root".into()),
        config_revision: None,
        transfer_mode: Some(TransferMode::Copy),
        scrape: false,
        hooks: None,
        policy_hooks: None,
        submitter: Some(&test_submitter::DirectTestSubmitter(&qbit)),
        naming: None,
        preserve_removed: false,
        overlap: Default::default(),
        absolute: None,
        renamed_destinations: Default::default(),
    })
    .unwrap();

    assert_eq!(outcome.files.len(), 1);
    assert!(outcome.files[0].file.path.is_file());
    assert_eq!(outcome.files[0].file.media_id, media.id);
    assert_eq!(outcome.files[0].file.resolution.as_deref(), Some("2160p"));
}

#[test]
fn transmission_tracker_warning_keeps_task_while_local_error_triggers_source_fallback() {
    use downloader::{TransmissionConfig, TransmissionDownloader};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicI64, Ordering};

    let primary_enclosure = "magnet:?xt=urn:btih:1111111111111111111111111111111111111111";
    let backup_enclosure = "magnet:?xt=urn:btih:2222222222222222222222222222222222222222";
    let primary_hash = "1111111111111111111111111111111111111111";
    let backup_hash = "2222222222222222222222222222222222222222";
    let primary_tag = downloader::ownership_tag(primary_enclosure);

    let primary_error = Arc::new(AtomicI64::new(1));
    let err_srv = primary_error.clone();
    let tag_srv = primary_tag.clone();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
            let req = read_request(&mut stream);
            let err_code = err_srv.load(Ordering::Acquire);
            let body = if req.contains("session-get") {
                r#"{"result":"success","arguments":{"rpc-version":17}}"#.to_string()
            } else if req.contains("torrent-add") {
                format!(
                    r#"{{"result":"success","arguments":{{"torrent-added":{{"id":2,"hashString":"{backup_hash}"}}}}}}"#
                )
            } else if req.contains("torrent-set") {
                r#"{"result":"success","arguments":{}}"#.to_string()
            } else if req.contains("torrent-get") {
                if req.contains(backup_hash) {
                    r#"{"result":"success","arguments":{"torrents":[]}}"#.to_string()
                } else {
                    format!(
                        r#"{{"result":"success","arguments":{{"torrents":[{{"id":1,"name":"The.Matrix.1999.2160p.BluRay.x265-PRIMARY","hashString":"{primary_hash}","sizeWhenDone":1000,"percentDone":0.3,"downloadDir":"/downloads","error":{err_code},"status":4,"labels":["crawler-media","{tag_srv}"],"files":[{{"name":"matrix.mkv"}}],"fileStats":[{{"wanted":true}}]}}]}}}}"#
                    )
                }
            } else {
                r#"{"result":"success","arguments":{}}"#.to_string()
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nX-Transmission-Session-Id: tr-sess\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });

    let tr = TransmissionDownloader::connect(TransmissionConfig {
        url: format!("http://{addr}/transmission/rpc"),
        username: None,
        password: None,
        path_maps: vec![],
    })
    .unwrap();

    let media = Media {
        id: MediaId::new(),
        kind: MediaKind::Movie,
        title: "The Matrix".into(),
        year: None,
        original_title: None,
        aliases: Vec::new(),
        tmdb_id: None,
        douban_id: None,
        tvdb_id: None,
        bangumi_id: None,
        anilist_id: None,
    };
    let filter = Filter {
        id: FilterId::new(),
        name: "uhd".into(),
        atoms: vec![
            FilterAtom {
                priority: 100,
                rule: AtomRule::Resolution("2160p".into()),
                exclude: false,
            },
            FilterAtom {
                priority: 50,
                rule: AtomRule::Resolution("1080p".into()),
                exclude: false,
            },
        ],
        keep_old_versions: false,
    };
    let subscribe = Subscribe {
        id: SubscribeId::new(),
        user_id: UserId::new(),
        media_id: media.id,
        coverage: Coverage::Movie,
        fetch_mode: FetchMode::Search,
        filter_id: filter.id,
        wash_cut: false,
        keep_old_versions: false,
        wash_cut_filter_id: None,
        full_season_pack: false,
        downloader_id: None,
        library_id: None,
        tracking_state: "active".into(),
        follow_future: false,
        search_interval_secs: 1800,
    };
    let make_torrent = |title: &str, enclosure: &str, seeders: u32| Torrent {
        site_id: SiteId::new(),
        title: title.into(),
        enclosure: enclosure.into(),
        size_bytes: Some(1000),
        seeders: Some(seeders),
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
    };

    let tmp = tempfile::tempdir().unwrap();
    let library_root = tmp.path().join("library");
    let submitter = test_submitter::DirectTestSubmitter(&tr);

    // 1) Tracker warning (error=1) keeps primary candidate without rejecting or falling back.
    primary_error.store(1, Ordering::Release);
    let warn_added = subscribe::admit_and_add(RunInput {
        subscribe: &subscribe,
        media: &media,
        filter: &filter,
        wash_filter: None,
        torrents: vec![
            make_torrent(
                "The.Matrix.1999.2160p.BluRay.x265-AAA",
                primary_enclosure,
                50,
            ),
            make_torrent(
                "The.Matrix.1999.1080p.BluRay.x265-ZZZ",
                backup_enclosure,
                10,
            ),
        ],
        search_keywords: vec![],
        facts: SubscribeFacts::default(),
        downloader: &tr,
        library_root: &library_root,
        library_id: Some(domain::LibraryId::new()),
        root_id: Some("test-root".into()),
        config_revision: None,
        transfer_mode: Some(TransferMode::Copy),
        scrape: false,
        hooks: None,
        policy_hooks: None,
        submitter: Some(&submitter),
        naming: None,
        preserve_removed: false,
        overlap: Default::default(),
        absolute: None,
        renamed_destinations: Default::default(),
    })
    .unwrap();
    assert!(warn_added.broken.is_empty());
    assert!(warn_added.outcome.rejected_enclosures.is_empty());
    assert_eq!(warn_added.chosen.len(), 1);
    assert_eq!(warn_added.chosen[0].torrent.enclosure, primary_enclosure);

    // 2) Local error (error=3) rejects primary as broken and falls back to backup source.
    primary_error.store(3, Ordering::Release);
    let local_err_added = subscribe::admit_and_add(RunInput {
        subscribe: &subscribe,
        media: &media,
        filter: &filter,
        wash_filter: None,
        torrents: vec![
            make_torrent(
                "The.Matrix.1999.2160p.BluRay.x265-AAA",
                primary_enclosure,
                50,
            ),
            make_torrent(
                "The.Matrix.1999.1080p.BluRay.x265-ZZZ",
                backup_enclosure,
                10,
            ),
        ],
        search_keywords: vec![],
        facts: SubscribeFacts::default(),
        downloader: &tr,
        library_root: &library_root,
        library_id: Some(domain::LibraryId::new()),
        root_id: Some("test-root".into()),
        config_revision: None,
        transfer_mode: Some(TransferMode::Copy),
        scrape: false,
        hooks: None,
        policy_hooks: None,
        submitter: Some(&submitter),
        naming: None,
        preserve_removed: false,
        overlap: Default::default(),
        absolute: None,
        renamed_destinations: Default::default(),
    })
    .unwrap();
    assert_eq!(local_err_added.broken.len(), 1);
    assert_eq!(
        local_err_added.outcome.rejected_enclosures,
        vec![primary_enclosure.to_string()]
    );
    assert_eq!(local_err_added.chosen.len(), 1);
    assert_eq!(
        local_err_added.chosen[0].torrent.enclosure,
        backup_enclosure
    );
}
