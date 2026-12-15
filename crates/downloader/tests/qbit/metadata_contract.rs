//! Inert metadata contracts. The fixture serves login and reads only;
//! none of these tests creates, moves or modifies a download.
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use downloader::{Downloader, PathMap, QbitConfig, QbitDownloader, SelectionTarget};
use serde_json::{Value, json};

use super::{lifecycle, torrent_at};
use lifecycle::FakeServer;

const HASH: &str = "e3a2af68d0a2610382a01b0afc111631c934b4b3";
const OWNER: &str = "cm-op:confirmed-fixture";
const UNRELATED: &str = "cm-op:ordinary-unassociated-download";

fn task(tags: &str, progress: f64, active: &str, content: &str) -> Value {
    json!({
        "hash": HASH, "state": "downloading", "tags": tags,
        "save_path": "/completed", "download_path": active,
        "content_path": content, "progress": progress,
    })
}

fn read_only_qbit(
    observations: Vec<Value>,
    files: Value,
    prefs: Value,
    maps: Vec<PathMap>,
) -> (QbitDownloader, FakeServer) {
    assert!(!observations.is_empty());
    let count = AtomicUsize::new(0);
    let server = FakeServer::start(move |request, stream| {
        let mut fields = request.raw.split_whitespace();
        let method = fields.next().unwrap_or_default();
        let path = fields.next().and_then(|p| p.split('?').next());
        let (status, extra, body) = match (method, path) {
            ("POST", Some("/api/v2/auth/login")) => {
                ("200 OK", "Set-Cookie: SID=fixture\r\n", "Ok.".to_string())
            }
            ("GET", Some("/api/v2/torrents/info")) => (
                "200 OK",
                "",
                json!([observations[count
                    .fetch_add(1, Ordering::Relaxed)
                    .min(observations.len() - 1)]])
                .to_string(),
            ),
            ("GET", Some("/api/v2/torrents/files")) => ("200 OK", "", files.to_string()),
            ("GET", Some("/api/v2/app/preferences")) => ("200 OK", "", prefs.to_string()),
            _ => ("405 Method Not Allowed", "", String::new()),
        };
        lifecycle::respond(stream, status, extra, body.as_bytes());
    });
    let client = QbitDownloader::connect(QbitConfig {
        url: server.url(),
        username: "fixture".into(),
        password: "fixture".into(),
        api_key: None,
        category: None,
        path_maps: maps,
    })
    .unwrap();
    (client, server)
}

fn target(tag: Option<&str>) -> SelectionTarget<'_> {
    SelectionTarget {
        hash: HASH,
        task_instance_id: None,
        session_id: None,
        ownership_tag: tag,
    }
}

fn pack_files(complete: bool) -> Value {
    json!([
        {"name": "Pack/E01.mkv", "priority": 1, "progress": 1.0},
        {"name": "Pack/E02.mkv", "priority": 1, "progress": if complete {1.0} else {0.0}},
    ])
}

fn maps() -> Vec<PathMap> {
    vec![
        PathMap::new("/completed", "/fixture-mapped/completed"),
        PathMap::new("/incoming", "/fixture-mapped/incoming"),
    ]
}

#[test]
fn round30_selection_defers_an_unassociated_noop_instead_of_completing_the_plan() {
    for (expected, tags) in [(Some(OWNER), UNRELATED), (None, OWNER)] {
        let (client, _fixture) = read_only_qbit(
            vec![task(tags, 0.5, "/incoming", "/incoming/Pack")],
            pack_files(false),
            json!({}),
            vec![],
        );
        // Keep every file: even the unpatched path cannot send a mutation.
        // The distinction is only whether the deferred plan may be cleared.
        assert_eq!(
            client
                .select_files(&target(expected), &|_| true, &|| true)
                .unwrap(),
            None
        );
    }
}

#[test]
fn round30_selection_noop_requires_the_same_owner_after_metadata_read() {
    for (after, expected) in [(UNRELATED, None), (OWNER, Some(0))] {
        let (client, _fixture) = read_only_qbit(
            vec![
                task(OWNER, 0.5, "/incoming", "/incoming/Pack"),
                task(after, 0.5, "/incoming", "/incoming/Pack"),
            ],
            pack_files(false),
            json!({}),
            vec![],
        );
        assert_eq!(
            client
                .select_files(&target(Some(OWNER)), &|_| true, &|| true)
                .unwrap(),
            expected
        );
    }
}

#[test]
fn round30_active_path_uses_the_confirmed_download_directory_while_incomplete() {
    let item = torrent_at("https://metadata-fixture.invalid/episode-pack");
    for (download_path, prefs) in [
        ("/incoming", json!({"temp_path_enabled": false})),
        (
            "",
            json!({"temp_path_enabled": true, "temp_path": "/incoming"}),
        ),
    ] {
        let (client, _fixture) = read_only_qbit(
            vec![task(OWNER, 0.5, download_path, "/incoming/Pack")],
            pack_files(false),
            prefs,
            maps(),
        );
        assert_eq!(
            client
                .collectable_files_for_confirmed_task(&item, &target(Some(OWNER)))
                .unwrap(),
            (
                vec![PathBuf::from("/fixture-mapped/incoming/Pack/E01.mkv")],
                false
            )
        );
    }
}

#[test]
fn round30_active_path_waits_for_consistent_placement_evidence() {
    let item = torrent_at("https://metadata-fixture.invalid/episode-pack");
    for (observations, mappings) in [
        (vec![task(OWNER, 0.5, "/incoming", "/other/Pack")], maps()),
        (
            vec![task(OWNER, 0.5, "/incoming", "/incoming/Pack")],
            vec![PathMap::new("/completed", "/fixture-mapped/completed")],
        ),
        (
            vec![
                task(OWNER, 0.5, "/incoming", "/incoming/Pack"),
                task(OWNER, 1.0, "/incoming", "/incoming/Pack"),
            ],
            maps(),
        ),
    ] {
        let (client, _fixture) = read_only_qbit(
            observations,
            pack_files(false),
            json!({"temp_path_enabled": false}),
            mappings,
        );
        assert_eq!(
            client
                .collectable_files_for_confirmed_task(&item, &target(Some(OWNER)))
                .unwrap(),
            (Vec::new(), false)
        );
    }
}

#[test]
fn round30_active_path_defers_while_moving() {
    let item = torrent_at("https://metadata-fixture.invalid/moving-pack");
    let mut moving = task(OWNER, 0.5, "/incoming", "/incoming/Pack");
    moving["state"] = "moving".into();
    let (client, _fixture) = read_only_qbit(vec![moving], pack_files(false), json!({}), maps());
    assert_eq!(
        client
            .collectable_files_for_confirmed_task(&item, &target(Some(OWNER)))
            .unwrap(),
        (Vec::new(), false)
    );
}

fn completed_with_declared_download_path(download_path: &str, save_path: &str, content_path: &str) {
    let item = torrent_at("https://metadata-fixture.invalid/final-pack");
    let mut complete = task(OWNER, 1.0, download_path, content_path);
    complete["save_path"] = save_path.into();
    let (client, _fixture) = read_only_qbit(
        vec![complete],
        pack_files(true),
        json!({}),
        vec![PathMap::new(save_path, "/fixture-mapped/completed")],
    );
    assert_eq!(
        client
            .collectable_files_for_confirmed_task(&item, &target(Some(OWNER)))
            .unwrap(),
        (
            vec![
                PathBuf::from("/fixture-mapped/completed/Pack/E01.mkv"),
                PathBuf::from("/fixture-mapped/completed/Pack/E02.mkv"),
            ],
            true
        )
    );
}

#[test]
fn round30_completed_path_accepts_equivalent_directory_spelling() {
    completed_with_declared_download_path("/completed/", "/completed", "");
}

#[test]
fn round30_completed_path_accepts_final_subdirectory_of_temporary_volume() {
    completed_with_declared_download_path("/volume", "/volume/completed", "/volume/completed/Pack");
}

#[test]
fn round30_active_path_keeps_the_normal_completed_destination() {
    let item = torrent_at("https://metadata-fixture.invalid/episode-pack");
    let (client, _fixture) = read_only_qbit(
        vec![task(OWNER, 1.0, "/incoming", "/completed/Pack")],
        pack_files(true),
        json!({}),
        maps(),
    );
    assert_eq!(
        client
            .collectable_files_for_confirmed_task(&item, &target(Some(OWNER)))
            .unwrap(),
        (
            vec![
                PathBuf::from("/fixture-mapped/completed/Pack/E01.mkv"),
                PathBuf::from("/fixture-mapped/completed/Pack/E02.mkv"),
            ],
            true
        )
    );
}
