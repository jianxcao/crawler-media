//! End-to-end retained-file contracts using only temporary roots and a loopback
//! downloader. Its delete endpoint removes the remote task, never a host file.
#[path = "../support/lifecycle.rs"]
mod lifecycle;

use super::*;
use downloader::{PathMap, QbitConfig, QbitDownloader};
use lifecycle::{FakeServer, respond};
use std::fs;

const HASH: &str = "ab31000011111111111111111111111111111111";
const TAG: &str = "cm-op:r31";
const BYTES: [u8; 4096] = [7; 4096];

#[derive(Clone, Copy, PartialEq)]
enum Layout {
    Unmapped,
    SamePath,
    UnsettledSibling,
    NestedHost,
    Split,
    MissingSecond,
}

fn qbit(root: &Path, layout: Layout) -> FakeServer {
    let paths = match layout {
        Layout::NestedHost => vec!["sub/first.mkv"],
        Layout::Split | Layout::MissingSecond => vec!["first.mkv", "nested/second.mkv"],
        _ => vec!["first.mkv"],
    };
    let info = json!([{
        "hash": HASH, "tags": TAG, "name":"Bundle", "progress":1.0,
        "save_path": root, "state":"uploading", "size": 4096 * paths.len(),
    }]);
    let files: Vec<_> = paths
        .iter()
        .enumerate()
        .map(|(i, name)| json!({"index":i, "name":name, "size":4096, "progress":1.0, "priority":1}))
        .collect();
    let present = AtomicBool::new(true);
    FakeServer::start(move |req, stream| {
        if layout == Layout::UnsettledSibling
            && req.raw.starts_with("GET /api/v2/torrents/info?hashes=")
            && !req.raw.contains(HASH)
        {
            // An empty global list cannot settle the sibling admission: its
            // individual reconciliation is still temporarily unavailable.
            respond(stream, "503 Service Unavailable", "", b"pending");
            return;
        }
        let value = if req.raw.starts_with("GET /api/v2/torrents/info") {
            if present.load(Ordering::SeqCst) {
                info.clone()
            } else {
                json!([])
            }
        } else if req.raw.starts_with("GET /api/v2/torrents/files") {
            json!(files)
        } else if req.raw.starts_with("POST /api/v2/torrents/delete") {
            assert_eq!(
                req.body,
                format!("hashes={HASH}&deleteFiles=false").as_bytes()
            );
            present.store(false, Ordering::SeqCst);
            json!({})
        } else {
            assert!(
                req.raw.starts_with("POST /api/v2/auth/login"),
                "unexpected request"
            );
            respond(
                stream,
                "200 OK",
                "Set-Cookie: SID=fixture; Path=/\r\n",
                b"Ok.",
            );
            return;
        };
        respond(stream, "200 OK", "", value.to_string().as_bytes());
    })
}

struct Retained {
    env: HttpEnv,
    site: domain::SiteId,
    task: String,
    first: PathBuf,
    second: PathBuf,
    _server: FakeServer,
}

impl Retained {
    async fn new(layout: Layout, admin: bool) -> Self {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let root = dir.path().join("data2");
        let second_root = dir.path().join("second");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&second_root).unwrap();
        let first = if layout == Layout::NestedHost {
            fs::create_dir(root.join("sub")).unwrap();
            root.join("sub/first.mkv")
        } else {
            root.join("first.mkv")
        };
        let second = second_root.join("second.mkv");
        fs::write(&first, BYTES).unwrap();
        let split = matches!(layout, Layout::Split | Layout::MissingSecond);
        let mut maps = vec![];
        if split {
            maps.push(PathMap::new(
                root.join("nested").to_str().unwrap(),
                &second_root,
            ));
            if layout == Layout::Split {
                fs::write(&second, BYTES).unwrap();
            }
        }
        if layout != Layout::Unmapped {
            maps.push(PathMap::new(root.to_str().unwrap(), &root));
        }
        let server = qbit(&root, layout);
        let dl = QbitDownloader::connect(QbitConfig {
            url: server.url(),
            username: "fixture".into(),
            password: "fixture".into(),
            api_key: None,
            category: None,
            path_maps: maps.clone(),
        })
        .unwrap();
        // Task-center removal settles only ownership bound to its frozen endpoint.
        let endpoint = dl.endpoint().expect("local qBittorrent endpoint");
        let (env, site, id) = env_with_dl(dir, Arc::new(dl));
        let mut row = env.state.store().get_downloader(id).unwrap().unwrap();
        row.url = server.url();
        row.path_maps = maps;
        env.state.store().save_downloader(&row).unwrap();
        let size = if split { 8192 } else { 4096 };
        let task = support::seed_boost_task_at(
            &env.state.store(),
            id,
            site,
            TAG,
            HASH,
            BoostTaskState::Seeding,
            size,
            0,
            Some(false),
            None,
            Some(endpoint),
        );
        if admin {
            let (status, _, body) = env
                .send(req_json(
                    "DELETE",
                    &format!(
                        "/api/v1/downloaders/tasks/{HASH}?delete_files=false&downloader_id={id}"
                    ),
                    Some(TOKEN),
                    &[],
                    None,
                ))
                .await;
            assert_eq!(status, StatusCode::OK, "{body}");
        } else {
            let op = run_boost_cmd(
                &env,
                TOKEN,
                "r31-retain",
                "downloader.delete-task",
                json!({"task_id":task}),
            )
            .await;
            assert_eq!(op["state"], "succeeded", "{op}");
        }
        let fixture = Self {
            env,
            site,
            task,
            first,
            second,
            _server: server,
        };
        fixture.assert_retained(size);
        fixture
    }

    fn fact(&self) -> store::BoostTaskFactRecord {
        self.env
            .state
            .store()
            .get_boost_task_fact(&self.task)
            .unwrap()
            .unwrap()
    }

    fn assert_retained(&self, size: i64) {
        let fact = self.fact();
        assert_eq!(fact.state, BoostTaskState::RetainedOnly);
        assert_eq!(fact.retained_bytes, size);
        assert!(fact.cleanup_plan_handle.is_none());
        assert_eq!(fs::read(&self.first).unwrap(), BYTES);
    }

    async fn prepare(&self, key: &str) -> Value {
        run_boost_cmd(
            &self.env,
            TOKEN,
            key,
            "downloader.prepare-cleanup",
            json!({"task_ids":[self.task]}),
        )
        .await
    }

    async fn confirmation(&self) -> Value {
        let op = self.prepare("r31-prepare").await;
        assert_eq!(op["state"], "succeeded", "{op}");
        let plan = &op["result"];
        let handle = plan["plan_handle"].as_str().unwrap();
        let (st, _, body) = self
            .env
            .send(req_json(
                "GET",
                &format!("/api/v1/plugins/cm.boost/brush-cleanup-preview?plan_handle={handle}"),
                Some(TOKEN),
                &[],
                None,
            ))
            .await;
        let token = &assert_ok(st, &body, StatusCode::OK)["confirmation_token"];
        json!({"host_file_plan_handle":handle,"revision":plan["revision"],"confirmation_token":token})
    }

    async fn confirm(&self, payload: Value) -> Value {
        run_boost_cmd(
            &self.env,
            TOKEN,
            "r31-confirm",
            "downloader.delete-files",
            payload,
        )
        .await
    }

    fn disabled_downloader(&self, root: Option<&Path>) -> DownloaderId {
        let store = self.env.state.store();
        let dl = self.env.insert_downloader("DisabledSibling");
        let mut row = store.get_downloader(dl).unwrap().unwrap();
        row.enabled = false;
        row.path_maps = root
            .into_iter()
            .map(|p| PathMap::new("/shared", p))
            .collect();
        store.save_downloader(&row).unwrap();
        dl
    }

    fn add_disabled_sibling(&self, root: Option<&Path>) -> String {
        let store = self.env.state.store();
        let dl = self.disabled_downloader(root);
        seed_boost_task(
            &store,
            dl,
            self.site,
            "r31-live",
            "ba31000011111111111111111111111111111111",
            BoostTaskState::Seeding,
            4096,
            0,
            Some(false),
            None,
        )
    }
}

#[path = "round32.rs"]
mod round32;

#[tokio::test]
async fn round31_unmapped_remote_cannot_create_a_host_plan() {
    for admin in [false, true] {
        let f = Retained::new(Layout::Unmapped, admin).await;
        let op = f.prepare("r31-unmapped").await;
        assert_eq!(op["state"], "rejected", "{op}");
        f.assert_retained(4096);
    }
}

#[tokio::test]
async fn round31_partial_evidence_cannot_authorize_even_a_missing_target() {
    let f = Retained::new(Layout::MissingSecond, false).await;
    let op = f.prepare("r31-partial").await;
    assert_eq!(op["state"], "rejected", "{op}");
    f.assert_retained(8192);
}

#[tokio::test]
async fn round31_disabled_sibling_blocks_overlap_and_unknown_roots_until_retired() {
    for mode in ["same", "parent", "unknown"] {
        let f = Retained::new(Layout::SamePath, false).await;
        let root = match mode {
            "same" => f.first.parent(),
            "parent" => Some(f.env._dir.path()),
            _ => None,
        };
        let sibling = f.add_disabled_sibling(root);
        let op = f.prepare("r31-disabled").await;
        assert_eq!(op["state"], "rejected", "{mode}: {op}");
        f.assert_retained(4096);
        f.env
            .state
            .store()
            .mark_boost_task_retained_with_paths(&sibling, 1, 4096, None, api::job_loop::unix_now())
            .unwrap();
        let op = f.prepare("r31-no-longer-active").await;
        assert_eq!(op["state"], "succeeded", "{op}");
    }
}

#[tokio::test]
async fn round31_replaced_root_before_planning_never_proves_absence() {
    let f = Retained::new(Layout::Split, false).await;
    let root = f.second.parent().unwrap();
    let original = root.with_extension("original");
    fs::rename(root, &original).unwrap();
    fs::create_dir(root).unwrap();
    let op = f.prepare("r31-root").await;
    assert_eq!(op["state"], "rejected", "{op}");
    f.assert_retained(8192);
    assert_eq!(fs::read(original.join("second.mkv")).unwrap(), BYTES);
}

#[cfg(unix)]
#[tokio::test]
async fn round31_disabled_sibling_alias_blocks_after_preview_but_not_a_disjoint_root() {
    let f = Retained::new(Layout::SamePath, false).await;
    let payload = f.confirmation().await;
    let alias = f.env._dir.path().join("alias");
    std::os::unix::fs::symlink(f.first.parent().unwrap(), &alias).unwrap();
    f.add_disabled_sibling(Some(&alias));
    let op = f.confirm(payload).await;
    assert_eq!(op["state"], "rejected", "{op}");
    assert_eq!(op["phase"], "protection-denied:shared-path", "{op}");
    assert_eq!(fs::read(&f.first).unwrap(), BYTES);
    assert_eq!(f.fact().retained_bytes, 4096);

    let f = Retained::new(Layout::SamePath, true).await;
    // The server's SQLite directory is 'data'; the payload is in sibling 'data2'.
    let root = f.env._dir.path().join("data");
    let id = f.add_disabled_sibling(Some(&root));
    // A mutable Downloader row alone does not prove the old mapping.
    let op = f.prepare("r31-no-origin").await;
    assert_eq!(op["phase"], "protection-denied:shared-path", "{op}");
    f.assert_retained(4096);
    stage_original_manifest(&f, &id, &root);
    let op = f.confirm(f.confirmation().await).await;
    assert_eq!(op["state"], "succeeded", "{op}");
    assert!(!f.first.exists());
    assert_eq!(f.fact().retained_bytes, 0);
}

#[tokio::test]
async fn round31_replaced_root_after_preview_keeps_the_whole_batch() {
    for layout in [Layout::SamePath, Layout::Split] {
        let f = Retained::new(layout, false).await;
        let payload = f.confirmation().await;
        let before = f.fact();
        let file = if layout == Layout::Split {
            &f.second
        } else {
            &f.first
        };
        let root = file.parent().unwrap();
        let original = root.with_extension("original");
        fs::rename(root, &original).unwrap();
        fs::create_dir(root).unwrap();
        let op = f.confirm(payload).await;
        assert_eq!(op["state"], "rejected", "{op}");
        assert_eq!(
            fs::read(original.join(file.file_name().unwrap())).unwrap(),
            BYTES
        );
        if layout == Layout::Split {
            assert_eq!(fs::read(&f.first).unwrap(), BYTES);
        }
        let after = f.fact();
        assert_eq!(after.retained_bytes, before.retained_bytes);
        assert_eq!(after.cleanup_progress_json, before.cleanup_progress_json);
    }
}

#[tokio::test]
async fn round31_preflight_checks_every_identity_before_recording_progress() {
    let f = Retained::new(Layout::Split, false).await;
    let payload = f.confirmation().await;
    fs::rename(&f.second, f.second.with_extension("old")).unwrap();
    fs::write(&f.second, [8; 4096]).unwrap();
    let op = f.confirm(payload).await;
    assert_eq!(op["state"], "rejected", "{op}");
    assert_eq!(fs::read(&f.first).unwrap(), BYTES);
    assert_eq!(fs::read(&f.second).unwrap(), [8; 4096]);
    assert_eq!(f.fact().retained_bytes, 8192);
    assert!(f.fact().cleanup_progress_json.is_none());
}

#[tokio::test]
async fn round31_missing_file_on_original_root_is_recoverable() {
    let f = Retained::new(Layout::Split, true).await;
    let payload = f.confirmation().await;
    fs::remove_file(&f.second).unwrap();
    let op = f.confirm(payload).await;
    assert_eq!(op["state"], "succeeded", "{op}");
    assert!(!f.first.exists());
    assert_eq!(f.fact().retained_bytes, 0);
    assert_eq!(f.fact().state, BoostTaskState::Cleaned);
}

#[tokio::test]
async fn round31_cleanup_reopens_after_progress_and_never_reclaims_a_replacement() {
    for replaced in [true, false] {
        let mut f = Retained::new(Layout::Split, false).await;
        f.confirmation().await;
        let fact = f.fact();
        let path = f.first.canonicalize().unwrap();
        fs::remove_file(&f.first).unwrap();
        let handle = fact.cleanup_plan_handle.as_deref().unwrap();
        f.env
            .state
            .store()
            .record_boost_cleanup_progress(
                handle,
                fact.revision,
                &json!({"status":"deleting","deleted_paths":[path]}).to_string(),
                api::job_loop::unix_now(),
            )
            .unwrap();
        if replaced {
            fs::write(&f.first, BYTES).unwrap();
        }
        let HttpEnv {
            _dir: dir,
            app,
            state,
            ..
        } = f.env;
        drop((app, state));
        let state = ApiState::new_arc(
            Arc::new(Store::open(dir.path().join("data")).unwrap()),
            TOKEN.into(),
            RegistrySnapshot::builtin().unwrap(),
            Arc::new(NoopFetcher),
            Arc::new(MemoryDownloader::new(dir.path().join("data2"))),
        )
        .unwrap();
        f.env = HttpEnv {
            _dir: dir,
            app: router(state.clone()),
            state,
            member_token: String::new(),
        };
        let (st, _, body) = f
            .env
            .send(req_json(
                "GET",
                &format!("/api/v1/plugins/cm.boost/brush-cleanup-preview?plan_handle={handle}"),
                Some(TOKEN),
                &[],
                None,
            ))
            .await;
        let token = &assert_ok(st, &body, StatusCode::OK)["confirmation_token"];
        let op=f.confirm(json!({"host_file_plan_handle":handle,"revision":fact.revision,"confirmation_token":token})).await;
        if replaced {
            assert_eq!(op["state"], "rejected", "{op}");
            assert_eq!(f.fact().retained_bytes, 8192);
            assert_eq!(fs::read(&f.first).unwrap(), BYTES);
            assert_eq!(fs::read(&f.second).unwrap(), BYTES);
        } else {
            assert_eq!(op["state"], "succeeded", "{op}");
            assert_eq!(f.fact().retained_bytes, 0);
            assert!(!f.second.exists());
        }
    }
}

#[tokio::test]
async fn round31_incomplete_progress_preserves_existing_files_and_receipt() {
    let f = Retained::new(Layout::SamePath, false).await;
    let payload = f.confirmation().await;
    let fact = f.fact();
    let handle = fact.cleanup_plan_handle.as_deref().unwrap();
    let progress = json!({"status":"deleting","deleted_count":1}).to_string();
    f.env
        .state
        .store()
        .record_boost_cleanup_progress(handle, fact.revision, &progress, api::job_loop::unix_now())
        .unwrap();
    let op = f.confirm(payload).await;
    assert_eq!(op["state"], "rejected", "{op}");
    assert_eq!(fs::read(&f.first).unwrap(), BYTES);
    let after = f.fact();
    assert_eq!(after.retained_bytes, 4096);
    assert_eq!(after.cleanup_progress_json, Some(progress));
}

#[tokio::test]
async fn round31_cleanup_never_prunes_a_nested_mount() {
    let f = Retained::new(Layout::NestedHost, false).await;
    let payload = f.confirmation().await;
    let nested = f.first.parent().unwrap();
    let store = f.env.state.store();
    let mut row = store
        .get_downloader(f.fact().downloader_id)
        .unwrap()
        .unwrap();
    row.path_maps.push(PathMap::new("/other", nested));
    store.save_downloader(&row).unwrap();
    let op = f.confirm(payload).await;
    assert_eq!(op["state"], "succeeded", "{op}");
    assert!(!f.first.exists());
    assert!(nested.is_dir());
}

fn stage_original_manifest(f: &Retained, id: &str, root: &Path) {
    let store = f.env.state.store();
    let path = root.join("sibling.mkv");
    fs::write(&path, BYTES).unwrap();
    let data = support::plugin_http_support::plugins_fixture::cleanup_plan_json_with_identities(
        &store,
        id,
        root,
        &[root],
        &[&path],
    );
    let mut plan: Value = serde_json::from_str(&data).unwrap();
    plan["delete_intent"]["status"] = json!("pending");
    let rev = store.get_boost_task_fact(id).unwrap().unwrap().revision;
    store
        .stage_boost_task_delete_intent(id, rev, &plan.to_string(), api::job_loop::unix_now())
        .unwrap();
}

#[tokio::test]
async fn round31_disabled_sibling_original_root_survives_changed_mapping() {
    let f = Retained::new(Layout::SamePath, true).await;
    let id = f.add_disabled_sibling(Some(&f.env._dir.path().join("second")));
    // The retained payload and this sibling use different files in the original shared root.
    stage_original_manifest(&f, &id, f.first.parent().unwrap());
    let op = f.prepare("r31-remapped").await;
    assert_eq!(op["phase"], "protection-denied:shared-path", "{op}");
    f.assert_retained(4096);
}

#[tokio::test]
async fn round31_cleanup_uses_effective_default_mapping_not_union_with_db() {
    for env_matches in [true, false] {
        let mut f = Retained::new(Layout::SamePath, true).await;
        let store = f.env.state.store();
        let mut row = store
            .get_downloader(f.fact().downloader_id)
            .unwrap()
            .unwrap();
        let other = vec![PathMap::new("/different", f.env._dir.path().join("second"))];
        let effective = if env_matches {
            std::mem::replace(&mut row.path_maps, other)
        } else {
            other
        };
        row.username = Some("fixture".into());
        row.password = Some("fixture".into());
        store.save_downloader(&row).unwrap();
        let dynamic = api::DynamicDownloader::new(
            store.clone(),
            api::DownloaderEnv {
                qb_path_maps: effective,
                ..Default::default()
            },
            f.env._dir.path(),
        );
        let state = ApiState::new_arc(
            store,
            TOKEN.into(),
            RegistrySnapshot::builtin().unwrap(),
            Arc::new(NoopFetcher),
            Arc::new(dynamic),
        )
        .unwrap();
        f.env.app = router(state.clone());
        f.env.state = state;
        if env_matches {
            let op = f.confirm(f.confirmation().await).await;
            assert_eq!(op["state"], "succeeded", "{op}");
            assert_eq!(f.fact().retained_bytes, 0);
        } else {
            let op = f.prepare("r31-env-drift").await;
            assert_eq!(op["phase"], "storage-root-changed", "{op}");
            f.assert_retained(4096);
        }
    }
}
