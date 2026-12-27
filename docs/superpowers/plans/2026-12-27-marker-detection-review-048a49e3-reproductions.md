# 048a49e3 审查复现补丁与运行记录

[审查总览](2026-12-27-marker-detection-review-048a49e3-index.md) · [插件动作和事件](2026-12-27-marker-detection-review-048a49e3-delivery.md) · [进程插件管理](2026-12-27-marker-detection-review-048a49e3-process.md) · [STRM](2026-12-27-marker-detection-review-048a49e3-strm.md) · [目录刷新](2026-12-27-marker-detection-review-048a49e3-refresh.md) · [测试服务](2026-12-27-marker-detection-review-048a49e3-tests.md)

基线为 `048a49e3eda96c99f0947b4696fe679d37e65771`。附录只改五个测试文件，四个由 `api_suite_4` 直接或间接注册，另一个是 `downloader` 的 `transmission` 集成测试。所有媒体文件、数据库和插件实例都由测试在临时目录创建，不要对实际媒体库执行这些操作。

## 本次执行结果

把当前提交的四个测试模块复制到临时目录，追加下列用例并用 `rustfmt` 格式化新增段落。通过仓库构建包装器调用 `rustc --test`，链接当前提交 `api_suite_4` 已编译的依赖和真实 API、Store，使用本地进程插件夹具。为避免共享进程级状态，第一组按 `review048a --test-threads=1 --nocapture` 串行运行。实际汇总为 `3 passed; 14 failed; 0 ignored; 121 filtered out`。之后在同一提交上单独编译并执行 N3 和 T1，两项均失败。共 19 项新增检查，16 项失败、3 项对照通过。T1 单行修正对照另行统计，详见[测试服务方案](2026-12-27-marker-detection-review-048a49e3-tests.md)。各行使用完整名称去掉公共前缀 `review048a_`。表中记录修复前的可观察结果。

| 任务 | 测试 | 当前结果 |
|---|---|---|
| A1 | `cancel_before_register` | 停用请求返回成功，`local=false strm=true late outcome=None` |
| A2 | `queue` | 连续三次处理数量均为 0。两个动作回执及第二个 Library 的扫描数为 `(None, None, 0)` |
| A3 | `pre_start` | 以逻辑时间推进重试，恢复前后均为 `DeadLetter, 5`，进程收到的事件为 `[]` |
| N1 | `foreign_install`、`foreign_upgrade` | 两个准备接口均返回 `202 Accepted`，结果中 `process_preview=null` |
| N1 | `foreign_live` | 实际升级返回 `400 plugin.invalid_component`，旧版从有 PID 变成 `Disabled` 且无 PID |
| N2 | `update_roots` | 操作成功且 Store 已切换根，同一 PID 未收到新根。随后仅改名就收到了包含新根的通知 |
| N3 | `host_exit` | macOS 第一进程 PID 为 51972，接管者为 51975，接管后第一进程仍写下 51972。两份夹具均有退出边界 |
| T1 | `split_rpc_body` | 本机回环 HTTP 200，但 `arguments` 为空，版本为 Null。临时副本启用阻塞读取后版本为 16 |
| S1 | `scan_staged`、`scan_committed` | 两种阶段均在扫描后多一个 LedgerId，恢复及重试删除后两个文件和两条账本记录均在 |
| S2 | `revert_missing` | 文件 ID 和路径已恢复，原片在盘，`Missing` 与预期 `Present` 不符 |
| R1 | `poster_outside`、`poster_outside_nfo_on` | 两种配置均把根外的海报和背景写成 `img-v2`，开启 NFO 还在根外创建了 502 字节的 `tvshow.nfo` |
| R2 | `backdrop` | 上传返回 `locked=true`，刷新后手工文件内容被 `img-v2` 替换 |
| R3 | `stored_poster` | 剧目录图片为 `img-v2`，账本仍指向季海报，文件图片接口返回 `season-art` |
| 对照 | `control_live_queue` | 单个有效动作获得 Applied，扫描数为 1 |
| 对照 | `control_no_scan` | 两个阶段在无扫描干扰时均只保留正确文件和原账本 ID |
| 对照 | `control_hidden_early` | 在视频 stat 时提前隐藏 Library 后，没有生成分集 NFO。该场景未列为缺陷 |

## 在新副本中复跑

以下是对等的 Cargo 复跑方法。附录文件位于原工作区，`git archive` 仅导出审查提交。务必在允许本机回环和 Unix socket 的环境运行。先核对补丁再将其应用到新副本。

```sh
set -eu
repo="$(git rev-parse --show-toplevel)"
report="$repo/docs/superpowers/plans/2026-12-27-marker-detection-review-048a49e3-reproductions.md"
work="$(mktemp -d /tmp/cm-048a-repro.XXXXXXXX)"
git -C "$repo" archive 048a49e3eda96c99f0947b4696fe679d37e65771 | tar -x -C "$work"
awk '/^```diff$/{on=1;next} on && /^```$/{exit} on' "$report" > "$work/review.diff"
cd "$work"
git apply --check --whitespace=error review.diff
git apply review.diff
python3 scripts/with-build-lock.py cargo nextest run --build-jobs 4 --test-threads 4 -p api -p downloader --no-fail-fast --show-progress=none --status-level=pass --final-status-level=fail -E 'test(review048a_)'
```

Cargo 命令供独立复验，审核时没有把补丁写入原仓库并跑该命令。若需要精确重复单进程顺序，使用 `python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 review048a_ -- --test-threads=1 --nocapture`。下一步只改本次任务的生产代码，直到对应红测和三个对照都通过。另用 `python3 scripts/with-build-lock.py cargo test -j4 -p downloader --test transmission review048a_ -- --test-threads=4` 复跑分段 RPC。执行所有方案后的 macOS 目标为 19 项通过，其他平台跳过仅针对 macOS 的 N3。检查完成清理本次新建的临时目录。

## 可应用的测试补丁

```diff
diff --git a/crates/api/tests/catalog_refresh_unified.rs b/crates/api/tests/catalog_refresh_unified.rs
index 275d3a0..5d89fe8 100644
--- a/crates/api/tests/catalog_refresh_unified.rs
+++ b/crates/api/tests/catalog_refresh_unified.rs
@@ -1268,3 +1268,266 @@ async fn review_efae_tv_locked_show_poster_and_fetch_failure_preserve_file() {
     run_global_catalog_refresh_job(&app).await;
     assert_eq!(std::fs::read(&show_poster).unwrap(), b"img-v1");
 }
+
+#[tokio::test]
+async fn review048a_poster_outside() {
+    review048a_tv(true, false).await;
+}
+#[tokio::test]
+async fn review048a_poster_outside_nfo_on() {
+    review048a_tv(true, true).await;
+}
+#[tokio::test]
+async fn review048a_stored_poster() {
+    review048a_tv(false, true).await;
+}
+async fn review048a_tv(boundary: bool, mirror_nfo: bool) {
+    let tmp = tempfile::tempdir_in("/tmp").unwrap();
+    let mock = MockTmdb::new(1, "Returning Series");
+    let poster = Arc::new(Mutex::new(Ok(b"img-v1".to_vec())));
+    let state = make_state(tmp.path(), mock.clone(), poster.clone());
+    let app = router(state.clone());
+    let tv_dir = tmp.path().join("tv");
+    std::fs::create_dir_all(&tv_dir).unwrap();
+    let tv_show = make_media(MediaKind::Tv, "Show 200 v1", "200");
+    let ep1_path = tv_dir.join("Show/Season 1/Show - S01E01.mkv");
+    let root = if boundary {
+        ep1_path.parent().unwrap()
+    } else {
+        &tv_dir
+    };
+    std::fs::create_dir_all(root).unwrap();
+    let store = state.store();
+    let lib: LibraryId = store
+        .create_library(
+            MediaKind::Tv,
+            "TV",
+            &[root.to_str().unwrap()],
+            "everyone",
+            true,
+            &[],
+        )
+        .unwrap()
+        .id
+        .parse()
+        .unwrap();
+    store.insert_media(&tv_show).unwrap();
+    publish_file(
+        &store,
+        &lib,
+        &tv_show,
+        &ep1_path,
+        UnitKey::new(1, 1),
+        api::job_loop::unix_now() - DAY_SECS,
+    );
+    let (status, _) = json_body(
+        app.clone()
+            .oneshot(req(
+                "PUT",
+                "/api/v1/settings/scrape",
+                json!({"setting": {"mirror_nfo": mirror_nfo, "mirror_images": true}}),
+            ))
+            .await
+            .unwrap(),
+    )
+    .await;
+    assert_eq!(status, StatusCode::OK);
+
+    let season = ep1_path.parent().unwrap().join("poster.jpg");
+    let show = tv_dir.join("Show/poster.jpg");
+    let nfo = tv_dir.join("Show/tvshow.nfo");
+    let backdrop = tv_dir.join("Show/fanart.jpg");
+    std::fs::write(&backdrop, b"original-backdrop").unwrap();
+    std::fs::write(&season, b"season-art").unwrap();
+    std::fs::write(&show, b"keep-me").unwrap();
+
+    *mock.version.lock() = 2;
+    *poster.lock() = Ok(b"img-v2".to_vec());
+    run_global_catalog_refresh_job(&app).await;
+    let file = store
+        .file_coverage_by_path(ep1_path.to_str().unwrap())
+        .unwrap()
+        .unwrap()
+        .file;
+    let resp = app
+        .clone()
+        .oneshot(
+            Request::get(format!("/api/v1/posters/{}", file.file_id))
+                .body(Body::empty())
+                .unwrap(),
+        )
+        .await
+        .unwrap();
+    let bytes = to_bytes(resp.into_body(), 8192).await.unwrap();
+    let info = std::fs::read(&nfo).unwrap_or_default();
+
+    eprintln!(
+        "db={:?}, served={:?}, show={:?}, nfo.len={}",
+        file.poster_path,
+        bytes,
+        String::from_utf8_lossy(&std::fs::read(&show).unwrap()),
+        info.len()
+    );
+    assert_eq!(std::fs::read(&season).unwrap(), b"season-art");
+    if boundary {
+        eprintln!("backdrop={:?}", std::fs::read(&backdrop).unwrap());
+        if mirror_nfo {
+            assert!(!nfo.exists());
+        }
+        assert_eq!(std::fs::read(&show).unwrap(), b"keep-me");
+        assert_eq!(std::fs::read(&backdrop).unwrap(), b"original-backdrop");
+    } else {
+        assert_eq!(std::fs::read(&show).unwrap(), b"img-v2");
+        assert_eq!(file.poster_path.as_deref(), Some(show.as_path()));
+    }
+}
+
+#[tokio::test]
+async fn review048a_backdrop() {
+    let tmp = tempfile::tempdir_in("/tmp").unwrap();
+    let mock = MockTmdb::new(1, "Returning Series");
+    let poster = Arc::new(Mutex::new(Ok(b"img-v1".to_vec())));
+    let state = make_state(tmp.path(), mock.clone(), poster.clone());
+    let app = router(state.clone());
+    let movie_dir = tmp.path().join("tv");
+    std::fs::create_dir_all(&movie_dir).unwrap();
+    let movie = make_media(MediaKind::Movie, "Movie 100 v1", "100");
+    let video = movie_dir.join("Movie/Movie.mkv");
+    let root = &movie_dir;
+    std::fs::create_dir_all(root).unwrap();
+    let store = state.store();
+    let lib: LibraryId = store
+        .create_library(
+            MediaKind::Movie,
+            "Movies",
+            &[root.to_str().unwrap()],
+            "everyone",
+            true,
+            &[],
+        )
+        .unwrap()
+        .id
+        .parse()
+        .unwrap();
+    store.insert_media(&movie).unwrap();
+    publish_file(
+        &store,
+        &lib,
+        &movie,
+        &video,
+        UnitKey::WHOLE,
+        api::job_loop::unix_now() - DAY_SECS,
+    );
+    let (status, _) = json_body(
+        app.clone()
+            .oneshot(req(
+                "PUT",
+                "/api/v1/settings/scrape",
+                json!({"setting": {"mirror_nfo": false, "mirror_images": true}}),
+            ))
+            .await
+            .unwrap(),
+    )
+    .await;
+    assert_eq!(status, StatusCode::OK);
+
+    let target = video.parent().unwrap().join("fanart.jpg");
+    let url = format!("/api/v1/libraries/{lib}/items/{}/artwork/upload", movie.id);
+    let (code, body) = json_body(
+        app.clone()
+            .oneshot(req(
+                "POST",
+                &url,
+                json!({"kind":"backdrop","data_url":"data:image/jpeg;base64,/9j/bWFudWFs"}),
+            ))
+            .await
+            .unwrap(),
+    )
+    .await;
+    assert_eq!(code, StatusCode::OK, "{body}");
+    assert_eq!(body["data"]["locked"], true);
+    let original = std::fs::read(&target).unwrap();
+    assert!(original.ends_with(b"manual"));
+    *mock.version.lock() = 2;
+    *poster.lock() = Ok(b"img-v2".to_vec());
+    run_global_catalog_refresh_job(&app).await;
+    assert_eq!(std::fs::read(&target).unwrap(), original);
+}
+
+struct HideOnStat {
+    store: Arc<Store>,
+    library_id: String,
+    once: AtomicBool,
+}
+impl api::file_stat_read::FileStatRead for HideOnStat {
+    fn read_nfo(&self, _: &Path) -> Option<library::NfoMeta> {
+        None
+    }
+    fn metadata(&self, p: &Path) -> std::io::Result<std::fs::Metadata> {
+        let meta = std::fs::metadata(p)?;
+        if !self.once.swap(true, Ordering::SeqCst) {
+            self.store.begin_library_removal(&self.library_id).unwrap();
+        }
+        Ok(meta)
+    }
+}
+#[tokio::test]
+async fn review048a_control_hidden_early() {
+    let tmp = tempfile::tempdir_in("/tmp").unwrap();
+    let mock = MockTmdb::new(1, "Returning Series");
+    let poster = Arc::new(Mutex::new(Ok(b"img-v1".to_vec())));
+    let state = make_state(tmp.path(), mock.clone(), poster.clone());
+
+    let tv_dir = tmp.path().join("tv");
+    std::fs::create_dir_all(&tv_dir).unwrap();
+    let tv_show = make_media(MediaKind::Tv, "Show 200 v1", "200");
+    let ep1_path = tv_dir.join("Show/Season 1/Show - S01E01.mkv");
+    let root = &tv_dir;
+    std::fs::create_dir_all(root).unwrap();
+    let store = state.store();
+    let lib: LibraryId = store
+        .create_library(
+            MediaKind::Tv,
+            "TV",
+            &[root.to_str().unwrap()],
+            "everyone",
+            true,
+            &[],
+        )
+        .unwrap()
+        .id
+        .parse()
+        .unwrap();
+    store.insert_media(&tv_show).unwrap();
+    publish_file(
+        &store,
+        &lib,
+        &tv_show,
+        &ep1_path,
+        UnitKey::new(1, 1),
+        api::job_loop::unix_now() - DAY_SECS,
+    );
+    let app = router(state.with_file_stat_read(Arc::new(HideOnStat {
+        store: store.clone(),
+        library_id: lib.to_string(),
+        once: AtomicBool::new(false),
+    })));
+    let (status, _) = json_body(
+        app.clone()
+            .oneshot(req(
+                "PUT",
+                "/api/v1/settings/scrape",
+                json!({"setting": {"mirror_nfo": true, "mirror_images": true}}),
+            ))
+            .await
+            .unwrap(),
+    )
+    .await;
+    assert_eq!(status, StatusCode::OK);
+
+    let nfo = ep1_path.with_extension("nfo");
+    assert!(!nfo.exists());
+    run_global_catalog_refresh_job(&app).await;
+    assert!(!store.library_accepts_work(&lib.to_string()).unwrap());
+    assert!(!nfo.exists(), "created episode NFO after removing library");
+}
diff --git a/crates/api/tests/process_plugin_proxy/review_efae.rs b/crates/api/tests/process_plugin_proxy/review_efae.rs
index 0c4dcd9..3aed99e 100644
--- a/crates/api/tests/process_plugin_proxy/review_efae.rs
+++ b/crates/api/tests/process_plugin_proxy/review_efae.rs
@@ -527,3 +527,308 @@ async fn review_efae_event_without_library_read_strips_local_path() {
         "local_path must be stripped without library:read: {ev}"
     );
 }
+
+#[tokio::test]
+async fn review048a_queue() {
+    let env = ProxyEnv::new().await;
+    let a = add_root(&env, "Gone");
+    let b = add_root(&env, "Live");
+    env.install_with_refresh_grant(true).await;
+    let s = env.state.store();
+    for (id, lib) in [("first", &a), ("second", &b)] {
+        enqueue(
+            &env,
+            json!({"action_id":id,"kind":"library_refresh","library_id":lib}),
+        )
+        .await;
+    }
+    s.begin_library_removal(&a).unwrap();
+    assert!(!s.library_accepts_work(&a).unwrap());
+    assert!(s.library_accepts_work(&b).unwrap());
+    for _ in 0..3 {
+        let n =
+            api::plugins::process::action_consumer::drain_pending_actions(&env.state, PLUGIN_ID)
+                .await
+                .unwrap();
+        eprintln!("drained {n}");
+    }
+    let outcome = |id| {
+        s.get_action_receipt(PLUGIN_ID, id)
+            .unwrap()
+            .map(|r| r.outcome)
+    };
+    let got = (
+        outcome("first"),
+        outcome("second"),
+        s.scan_operations_for_library(&b).unwrap().len(),
+    );
+    env.state.plugins().process_supervisor().stop_all().await;
+    use store::plugins::PluginActionOutcome::{Applied, Rejected};
+    assert_eq!(got, (Some(Rejected), Some(Applied), 1));
+}
+#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
+async fn review048a_cancel_before_register() {
+    let env = ProxyEnv::new().await;
+    let lib_id = add_root(&env, "Library");
+    let local_file = env.dir.path().join("Library/Demo.mkv");
+    std::fs::write(&local_file, b"hello world").unwrap();
+    let media = domain::Media {
+        id: domain::MediaId::new(),
+        kind: MediaKind::Movie,
+        title: "Demo".into(),
+        year: Some(2024),
+        original_title: None,
+        tmdb_id: None,
+        douban_id: None,
+        tvdb_id: None,
+        bangumi_id: None,
+        anilist_id: None,
+        aliases: Vec::new(),
+    };
+    env.state
+        .store()
+        .insert_media(&media)
+        .expect("insert media");
+    let file_id = domain::LedgerId::new();
+    publish_fixture_file(
+        &env.state.store(),
+        &FixtureFile {
+            file_id: Some(file_id),
+            media_id: media.id,
+            path: local_file.to_string_lossy().into_owned(),
+            season: None,
+            episode: None,
+            resolution: Some("1080p".into()),
+            codec: Some("h264".into()),
+            hdr: None,
+            quality_source: domain::QualitySource::Probe,
+            confidence: domain::Confidence::High,
+            filter_score: Some(80),
+            source_path: None,
+            transfer_mode: Some("copy".into()),
+        },
+    )
+    .expect("publish");
+
+    env.install_with_refresh_grant(true).await;
+    let store = env.state.store();
+    let published = store.file_coverage_by_id(file_id).unwrap().unwrap().file;
+    enqueue(&env, json!({"action_id":"late-replace","kind":"replace_with_strm",
+        "library_id":lib_id,"file_id":file_id.to_string(),"file_revision":published.version.revision,
+        "source_version":published.version.source_version,"relative_path":"Demo.mkv",
+        "strm_url":"http://127.0.0.1:18765/api/v1/plugins/cm.fixture/public/play/redirect",
+        "delete_local":true,"expected_size_bytes":11})).await;
+    let (held_tx, held_rx) = std::sync::mpsc::channel();
+    let (release_tx, release_rx) = std::sync::mpsc::channel();
+    let blocker = store.clone();
+    let worker = std::thread::spawn(move || {
+        blocker.with_writer(store::Db::Library, |_| {
+            held_tx.send(()).unwrap();
+            let _ = release_rx.recv_timeout(Duration::from_secs(6));
+            Ok(())
+        })
+    });
+    held_rx.recv_timeout(Duration::from_secs(3)).unwrap();
+
+    let st = env.state.clone();
+    let task = tokio::spawn(async move {
+        api::plugins::process::action_consumer::drain_pending_actions(&st, PLUGIN_ID).await
+    });
+    tokio::time::timeout(Duration::from_secs(3), async {
+        while store.writer_waiters(store::Db::Library) == 0 {
+            tokio::time::sleep(Duration::from_millis(20)).await;
+        }
+    })
+    .await
+    .unwrap();
+    let rev = store.get_plugin(PLUGIN_ID).unwrap().unwrap().revision;
+    let path = format!("/api/v1/plugins/{PLUGIN_ID}/disable");
+    let revision = format!("\"{rev}\"");
+    let disable = env.post_json(&path, &revision, json!({}));
+    let release = async {
+        tokio::time::timeout(Duration::from_secs(3), async {
+            while store.get_plugin(PLUGIN_ID).unwrap().unwrap().lifecycle
+                == store::plugins::PluginLifecycle::Enabled
+            {
+                tokio::time::sleep(Duration::from_millis(10)).await;
+            }
+        })
+        .await
+        .unwrap();
+        release_tx.send(()).unwrap();
+    };
+    let ((status, reply), _) = tokio::join!(disable, release);
+    let _ = task.await.unwrap();
+    env.state.plugins().process_supervisor().stop_all().await;
+    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
+    assert_eq!(reply["data"]["state"], "succeeded", "{reply}");
+    worker.join().unwrap().unwrap();
+    let late = store.get_action_receipt(PLUGIN_ID, "late-replace").unwrap();
+    assert!(
+        local_file.is_file() && !local_file.with_extension("strm").exists() && late.is_none(),
+        "local={} strm={} late outcome={:?}",
+        local_file.is_file(),
+        local_file.with_extension("strm").exists(),
+        late.map(|r| r.outcome)
+    );
+}
+
+#[tokio::test]
+async fn review048a_pre_start() {
+    let env = ProxyEnv::new().await;
+    let lib = add_root(&env, "Pending");
+    env.install_grant_and_enable().await;
+    let sup = env.state.plugins().process_supervisor().clone();
+    sup.stop_plugin(PLUGIN_ID).await.unwrap();
+    let t = 1_700_000_000_000;
+    emit(&env, "waiting", &lib, t);
+    for n in 0..=5 {
+        let _ = api::drain_plugin_events_for_test(&env.state, t + n * 60_000).await;
+    }
+    let waiting = env
+        .state
+        .store()
+        .get_delivery_receipt(OutboxDb::Library, "waiting", PLUGIN_ID)
+        .unwrap()
+        .unwrap();
+    api::plugins::process::lifecycle::start_enabled_process_plugins_on_startup(&env.state).await;
+    sup.wait_ready(PLUGIN_ID, Duration::from_secs(10))
+        .await
+        .unwrap();
+    let _ = api::drain_plugin_events_for_test(&env.state, t + 400_000).await;
+    let after = env
+        .state
+        .store()
+        .get_delivery_receipt(OutboxDb::Library, "waiting", PLUGIN_ID)
+        .unwrap()
+        .unwrap();
+    let events = debug(&env, "GET", "events").await;
+    sup.stop_all().await;
+    eprintln!("SDK events after readiness: {events}");
+    assert_eq!(
+        (
+            waiting.status,
+            waiting.attempt_count,
+            after.status,
+            after.attempt_count
+        ),
+        (
+            OutboxDeliveryStatus::Pending,
+            0,
+            OutboxDeliveryStatus::Delivered,
+            1
+        )
+    );
+    assert!(
+        events
+            .as_array()
+            .unwrap()
+            .iter()
+            .any(|e| e["event_id"] == "waiting")
+    );
+}
+
+async fn review048a_request(
+    env: &ProxyEnv,
+    method: &str,
+    url: &str,
+    body: Value,
+) -> (StatusCode, Value) {
+    let (status, _, bytes) = env
+        .send_raw(
+            Request::builder()
+                .method(method)
+                .uri(url)
+                .header("authorization", format!("Bearer {ADMIN_TOKEN}"))
+                .header("content-type", "application/json")
+                .body(Body::from(body.to_string()))
+                .unwrap(),
+        )
+        .await;
+    (status, serde_json::from_slice(&bytes).unwrap())
+}
+#[tokio::test]
+async fn review048a_update_roots() {
+    let env = ProxyEnv::new().await;
+    let id = add_root(&env, "Original");
+    env.install_grant_and_enable().await;
+    let sup = env.state.plugins().process_supervisor().clone();
+    let before = sup.status(PLUGIN_ID).pid.unwrap();
+    let url = format!("/api/v1/libraries/{id}");
+    let target = env.dir.path().join("Replacement");
+    std::fs::create_dir_all(&target).unwrap();
+    let (status, body) =
+        review048a_request(&env, "PATCH", &url, json!({"root_paths":[target]})).await;
+    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
+    let op = body["data"]["operation_id"].as_str().unwrap();
+    tokio::time::timeout(Duration::from_secs(6), async {
+        loop {
+            let (_, body) =
+                review048a_request(&env, "GET", &format!("{url}/operations/{op}"), Value::Null)
+                    .await;
+            if body["data"]["state"] == "succeeded" {
+                break;
+            }
+            tokio::time::sleep(Duration::from_millis(25)).await;
+        }
+    })
+    .await
+    .unwrap();
+    assert_eq!(
+        env.state
+            .store()
+            .get_library(&id)
+            .unwrap()
+            .unwrap()
+            .root_paths,
+        vec![target.clone()]
+    );
+    let updated = |events: &Value| {
+        events.as_array().unwrap().iter().any(|v| {
+            v["event_kind"] == "host.libraries.updated" && v.to_string().contains("Replacement")
+        })
+    };
+    let wait = || async {
+        for _ in 0..40 {
+            let events = debug(&env, "GET", "events").await;
+            if updated(&events) {
+                return true;
+            }
+            tokio::time::sleep(Duration::from_millis(50)).await;
+        }
+        false
+    };
+    let root_update = wait().await;
+    if !root_update {
+        let (s, _) = review048a_request(&env, "PATCH", &url, json!({"name":"Renamed"})).await;
+        assert_eq!(s, StatusCode::OK);
+        assert!(wait().await, "control failed");
+    }
+    let after = sup.status(PLUGIN_ID).pid;
+    sup.stop_all().await;
+    assert_eq!(after, Some(before));
+    assert!(root_update, "only rename notified the running process");
+}
+#[tokio::test]
+async fn review048a_control_live_queue() {
+    let env = ProxyEnv::new().await;
+    let id = add_root(&env, "Live");
+    env.install_with_refresh_grant(true).await;
+    enqueue(
+        &env,
+        json!({"action_id":"control","kind":"library_refresh","library_id":id}),
+    )
+    .await;
+    api::plugins::process::action_consumer::drain_pending_actions(&env.state, PLUGIN_ID)
+        .await
+        .unwrap();
+    let store = env.state.store();
+    let outcome = store
+        .get_action_receipt(PLUGIN_ID, "control")
+        .unwrap()
+        .map(|r| r.outcome);
+    let count = store.scan_operations_for_library(&id).unwrap().len();
+    env.state.plugins().process_supervisor().stop_all().await;
+    assert_eq!(outcome, Some(store::plugins::PluginActionOutcome::Applied));
+    assert_eq!(count, 1);
+}
diff --git a/crates/api/tests/process_plugin_supervisor/review_efae.rs b/crates/api/tests/process_plugin_supervisor/review_efae.rs
index 9f526bb..7dc5f52 100644
--- a/crates/api/tests/process_plugin_supervisor/review_efae.rs
+++ b/crates/api/tests/process_plugin_supervisor/review_efae.rs
@@ -148,3 +148,292 @@ async fn review_efae_starting_timeout_cleans_own_socket() {
         socket_path.display()
     );
 }
+
+fn review048a_foreign_fixture(version: &str) -> (Vec<u8>, String, &'static str) {
+    let platform = if current_host_platform() == Some("linux-arm64") {
+        "darwin-arm64"
+    } else {
+        "linux-arm64"
+    };
+    let bin_path = fixture_binary_path();
+    let bin_bytes = std::fs::read(&bin_path).unwrap_or_else(|e| {
+        panic!(
+            "build sdk process-fixture first ({}): {e}",
+            bin_path.display()
+        )
+    });
+    let bin_sha = sha256_hex(&bin_bytes);
+    let bin_entry = format!("bin/process-fixture-{platform}");
+    let manifest = format!(
+        r#"manifest_version = 1
+id = "{PLUGIN_ID}"
+name = "Process Fixture"
+version = "{version}"
+api = "1.0.0"
+runtime = "process"
+license = "MIT"
+authors = ["Test"]
+description = "Fixture"
+config_schema = "schemas/config.schema.json"
+state_schema = 1
+
+[process]
+health_path = "/healthz"
+startup_timeout_secs = 15
+drain_timeout_secs = 5
+max_restart_attempts = 5
+
+[process.binaries.{platform}]
+path = "{bin_entry}"
+sha256 = "{bin_sha}"
+
+[[components]]
+id = "main"
+entry = "process"
+world = "process-plugin"
+permissions = [
+  "library:read",
+  "events:transfer.completed",
+  "command:library.replace-with-strm",
+  "endpoints",
+  "endpoints:public",
+  "endpoints:external-redirect",
+]
+
+[[components.events]]
+id = "transfer.completed"
+
+[[components.endpoints]]
+id = "echo"
+method = "ANY"
+path = "/admin/*"
+auth = "user"
+input_schema = "{{}}"
+capabilities = []
+
+[[components.endpoints]]
+id = "play"
+method = "GET"
+path = "/play/*"
+auth = "public"
+allow_external_redirect = true
+streaming = true
+input_schema = "{{}}"
+capabilities = []
+"#
+    );
+    let cfg_schema = r#"{"$schema":"https://json-schema.org/draft/2020-12/schema","type":"object","additionalProperties":false,"properties":{}}"#;
+    let entries = BTreeMap::from([
+        ("plugin.toml".into(), manifest.into_bytes()),
+        (
+            "schemas/config.schema.json".into(),
+            cfg_schema.as_bytes().to_vec(),
+        ),
+        (bin_entry, bin_bytes),
+    ]);
+    let zip = build_deterministic_cmplugin_zip(&entries).expect("build zip");
+    (zip, bin_sha, platform)
+}
+
+#[tokio::test]
+async fn review048a_foreign_install() {
+    let env = TestEnv::new().await;
+    let (pkg, _, _) = review048a_foreign_fixture("0.1.0");
+    let uid = env.upload_package(&pkg).await;
+    let (status, body) = env
+        .post_json(
+            "/api/v1/plugin-installations/prepare",
+            "\"0\"",
+            "preview",
+            json!({ "upload_id": uid }),
+        )
+        .await;
+    assert!(
+        status.is_client_error(),
+        "status={status} result={}",
+        body["data"]["result"]["process_preview"]
+    );
+}
+
+#[tokio::test]
+async fn review048a_foreign_upgrade() {
+    let env = TestEnv::new().await;
+    let (old, _, _) = build_process_fixture_package();
+    let (new, _, _) = review048a_foreign_fixture("0.2.0");
+    let installed = env.install_fixture(&old).await;
+    let rev = installed["revision"].as_i64().unwrap();
+    let uid = env.upload_package(&new).await;
+    let (status, body) = env
+        .post_json(
+            &format!("/api/v1/plugins/{PLUGIN_ID}/upgrades/prepare"),
+            &format!("\"{rev}\""),
+            "preview-upgrade",
+            json!({"upload_id": uid,"version":"0.2.0",
+        "state_policy":"reset", "target_config":{"use_schema_defaults":true}}),
+        )
+        .await;
+    assert!(
+        status.is_client_error(),
+        "status={status} result={}",
+        body["data"]["result"]["process_preview"]
+    );
+}
+
+#[tokio::test]
+async fn review048a_foreign_live() {
+    let env = TestEnv::new().await;
+    enable_for_review(&env).await;
+    let sup = env.state.plugins().process_supervisor().clone();
+    let before = sup.status(PLUGIN_ID).pid.unwrap();
+    let (pkg_v2, _, _) = review048a_foreign_fixture("0.2.0");
+    let (_, detail) = env.get_json(&format!("/api/v1/plugins/{PLUGIN_ID}")).await;
+    let rev = detail["data"]["revision"].as_i64().unwrap();
+    let uid = env.upload_package(&pkg_v2).await;
+    let (sp, bp) = env
+        .post_json(
+            &format!("/api/v1/plugins/{PLUGIN_ID}/upgrades/prepare"),
+            &format!("\"{rev}\""),
+            "upg-reset-prep",
+            json!({
+                "upload_id": uid,
+                "version": "0.2.0",
+                "state_policy": "reset",
+                "target_config": { "use_schema_defaults": true },
+            }),
+        )
+        .await;
+    if sp.is_client_error() {
+        let after = sup.status(PLUGIN_ID).pid;
+        sup.stop_all().await;
+        assert_eq!(after, Some(before));
+        return;
+    }
+    assert_eq!(sp, StatusCode::ACCEPTED);
+    let prep = &bp["data"]["result"];
+    let reauth = env.reauth("plugin:upgrade").await;
+    let exec_body = json!({
+        "preparation_id": prep["preparation_id"],
+        "consent_token": prep["consent_token"],
+        "grants": [],
+        "state_policy": "reset",
+        "target_config_digest": prep["target_config_digest"],
+        "reauth_token": reauth,
+    });
+    let url = format!("/api/v1/plugins/{PLUGIN_ID}/upgrade");
+    let send = || {
+        env.send(
+            Request::post(&url)
+                .header("authorization", format!("Bearer {ADMIN_TOKEN}"))
+                .header("if-match", format!("\"{rev}\""))
+                .header("idempotency-key", "upg-reset-idem-1")
+                .header("content-type", "application/json")
+                .body(Body::from(exec_body.to_string()))
+                .unwrap(),
+        )
+    };
+    let (first, err) = send().await;
+
+    let after = sup.status(PLUGIN_ID).pid;
+    let state = env
+        .state
+        .store()
+        .get_plugin(PLUGIN_ID)
+        .unwrap()
+        .unwrap()
+        .lifecycle;
+    sup.stop_all().await;
+    eprintln!("switch={first} error={} state={state:?}", err["error"]);
+    assert_eq!(after, Some(before));
+}
+
+#[cfg(target_os = "macos")]
+#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
+async fn review048a_host_exit() {
+    use api::plugins::process::{ProcessPluginSpec, ProcessSupervisor};
+    let key = "CM_048A_EPHEMERAL_CHILD_ROOT";
+    let tmp = tempfile::tempdir_in("/tmp").unwrap();
+    let role = std::env::var_os(key);
+    let base = role
+        .clone()
+        .map(PathBuf::from)
+        .unwrap_or_else(|| tmp.path().to_owned());
+    let binary = base.join("ephemeral-test");
+    let private = plugin_data_dir(&base, PLUGIN_ID);
+    let old = private.join("old-started");
+    let new = private.join("new-started");
+    let overlap = private.join("overlap");
+    let script = br#"#!/bin/sh
+if [ -f old-started ]; then
+    echo "$$" > new-started
+    /bin/sleep 2
+    exit 0
+fi
+echo "$$" > old-started
+i=0
+while [ "$i" -lt 80 ]; do
+    if [ -f new-started ]; then
+        echo "$$" > overlap
+        exit 0
+    fi
+    /bin/sleep 0.05
+    i=$((i+1))
+done
+"#;
+    if role.is_none() {
+        std::fs::write(&binary, script).unwrap();
+        let me = std::env::current_exe().unwrap();
+        let name = std::thread::current().name().unwrap().to_owned();
+        let status = std::process::Command::new(me)
+            .args(["--exact", &name, "--test-threads=1", "--nocapture"])
+            .env(key, &base)
+            .status()
+            .unwrap();
+        assert!(status.success() && old.is_file());
+        assert!(!new.exists());
+    }
+    let sup = ProcessSupervisor::new();
+    let spec = ProcessPluginSpec {
+        plugin_id: PLUGIN_ID.into(),
+        version: "0.1.0".into(),
+        generation: 1,
+        package_hash: "b".repeat(64),
+        binary_path: binary,
+        binary_sha256: sha256_hex(script),
+        platform: current_host_platform().unwrap().into(),
+        host_data_dir: base.clone(),
+        plugin_data_dir: private.clone(),
+        socket_path: compute_socket_path(&base, PLUGIN_ID),
+        config_json: "{}".into(),
+        libraries_json: "[]".into(),
+        writable_dirs_json: "{}".into(),
+        startup_timeout: Duration::from_secs(10),
+        graceful_shutdown_timeout: Duration::from_secs(1),
+        health_path: "/healthz".into(),
+        max_restart_attempts: 1,
+        log_dir: api::plugins::process::plugin_log_dir(&base),
+        log_level: "info".into(),
+    };
+    sup.start_plugin(spec, true, true, Arc::new(|| Ok("[]".into())))
+        .await
+        .unwrap();
+    let wanted = if role.is_some() { &old } else { &new };
+    tokio::time::timeout(Duration::from_secs(9), async {
+        while !wanted.is_file() {
+            tokio::time::sleep(Duration::from_millis(10)).await;
+        }
+    })
+    .await
+    .unwrap();
+    if role.is_some() {
+        drop(tmp);
+        std::process::exit(0);
+    }
+    tokio::time::sleep(Duration::from_millis(350)).await;
+    sup.stop_all().await;
+    let first = std::fs::read_to_string(&old).unwrap();
+    let second = std::fs::read_to_string(&new).unwrap();
+    let late = std::fs::read_to_string(&overlap).ok();
+    eprintln!("first={first:?} second={second:?} late={late:?}");
+    assert_ne!(first, second);
+    assert!(late.is_none(), "first process wrote after takeover");
+}
diff --git a/crates/api/tests/strm_transition.rs b/crates/api/tests/strm_transition.rs
index 1914e5e..124a753 100644
--- a/crates/api/tests/strm_transition.rs
+++ b/crates/api/tests/strm_transition.rs
@@ -2688,3 +2688,155 @@ async fn review_f7_confirmed_control() {

 #[path = "strm_transition/f7_controls.rs"]
 mod f7_controls;
+
+fn review048a_transition(
+    commit: bool,
+    fix2: &PresenceFixture,
+) -> (LedgerId, std::path::PathBuf, std::path::PathBuf) {
+    let rel2 = "Movie (2024)/Movie (2024).mkv";
+    let (lib2, fid2, mkv2, _, sz2) = seed_local_movie(fix2, rel2, false);
+    let strm2 = mkv2.with_extension("strm");
+    let strm_body = format!("{STRM_URL}\n");
+    std::fs::write(&strm2, &strm_body).unwrap();
+    let meta_old = std::fs::metadata(&mkv2).unwrap();
+    let meta_strm = std::fs::metadata(&strm2).unwrap();
+    let obs_strm = library::observe_source(&strm2).unwrap();
+    let s2 = fix2.state.store();
+    let lkp2 = s2.resolve_strm_transition_target(lib2, None, rel2).unwrap();
+    let id_of = |m: &std::fs::Metadata| {
+        #[cfg(unix)]
+        {
+            use std::os::unix::fs::MetadataExt;
+            (
+                m.dev(),
+                m.ino(),
+                m.mtime()
+                    .saturating_mul(1_000_000_000)
+                    .saturating_add(m.mtime_nsec()),
+            )
+        }
+        #[cfg(not(unix))]
+        {
+            (0u64, 0u64, 0i64)
+        }
+    };
+    let (odev, oino, omtime) = id_of(&meta_old);
+    let (sdev, sino, smtime) = id_of(&meta_strm);
+    s2.register_pending_strm_transition(&store::library_write::RegisterPendingStrmTransition {
+        transition_id: "tx-staged-ctrl".into(),
+        library_id: lib2,
+        config_revision: lkp2.config_revision,
+        file_id: fid2,
+        expected: lkp2.file.version.clone(),
+        old_size: sz2,
+        old_device: odev,
+        old_inode: oino,
+        old_mtime_ns: omtime,
+        temp_path: std::path::PathBuf::new(),
+        strm_path: strm2.clone(),
+        strm_size: meta_strm.len(),
+        strm_device: sdev,
+        strm_inode: sino,
+        strm_mtime_ns: smtime,
+        strm_source_version: obs_strm.source_version.clone(),
+        strm_content_digest: obs_strm.content_digest.clone(),
+        delete_local: true,
+        created_at_ms: 1000,
+    })
+    .unwrap();
+
+    if commit {
+        s2.commit_pending_strm_transition("tx-staged-ctrl").unwrap();
+    }
+    (fid2, mkv2, strm2)
+}
+
+#[test]
+fn review048a_scan_committed() {
+    check048a(true);
+}
+#[test]
+fn review048a_scan_staged() {
+    check048a(false);
+}
+fn check048a(commit: bool) {
+    let fix = PresenceFixture::new();
+    let (id, old, target) = review048a_transition(commit, &fix);
+    let store = fix.state.store();
+    let other = fix.root.join("Other (2025)/Other (2025).mkv");
+    std::fs::create_dir_all(other.parent().unwrap()).unwrap();
+    std::fs::write(&other, b"fake-video-bytes-for-strm-transition").unwrap();
+    let get = |p: &std::path::Path| {
+        store
+            .file_coverage_by_path(p.to_str().unwrap())
+            .unwrap()
+            .map(|c| c.file.file_id)
+    };
+    let before = (get(&old), get(&target));
+    assert!(store.list_pending_strm_transitions().unwrap().len() == 1);
+    let rt = tokio::runtime::Runtime::new().unwrap();
+    rt.block_on(fix.scan_and_wait_completed(&fix.library_id));
+    assert!(get(&other).is_some());
+    let scanned = (get(&old), get(&target));
+    api::strm_transition::recover_pending_strm_transitions(&fix.state).unwrap();
+    api::strm_transition::retry_queued_deletions_for_test(&fix.state).unwrap();
+    let recovered = (get(&old), get(&target), old.exists(), target.exists());
+    eprintln!("commit={commit} before={before:?} scanned={scanned:?} recovered={recovered:?}");
+    assert_eq!(scanned, before);
+    assert_eq!(
+        recovered,
+        if commit {
+            (None, Some(id), false, true)
+        } else {
+            (Some(id), None, true, false)
+        }
+    );
+}
+
+#[test]
+fn review048a_revert_missing() {
+    let fix = PresenceFixture::new();
+    let (file_id, old, target) = committed_for_review(&fix);
+    let store = fix.state.store();
+    let cov = store.file_coverage_by_id(file_id).unwrap().unwrap();
+    let offline = target.with_extension("offline");
+    std::fs::rename(&target, &offline).unwrap();
+    let result = store
+        .apply_ledger_presence(
+            &[store::LedgerPresenceObservation {
+                observed_source: None,
+                path_key: cov.path_key.clone(),
+                file: cov.clone(),
+                missing_at: None,
+                presence: domain::FilePresence::Missing,
+            }],
+            store::LedgerPresenceMode::Verify,
+            9000,
+        )
+        .unwrap();
+    assert_eq!(result.missing, 1);
+
+    api::strm_transition::recover_pending_strm_transitions(&fix.state).unwrap();
+    let restored = store.file_coverage_by_id(file_id).unwrap().unwrap().file;
+    assert_eq!(restored.path, old);
+    assert!(old.is_file());
+    assert_eq!(restored.presence, domain::FilePresence::Present);
+}
+#[test]
+fn review048a_control_no_scan() {
+    for commit in [false, true] {
+        let fix = PresenceFixture::new();
+        let (id, old, target) = review048a_transition(commit, &fix);
+        api::strm_transition::recover_pending_strm_transitions(&fix.state).unwrap();
+        api::strm_transition::retry_queued_deletions_for_test(&fix.state).unwrap();
+        let file = fix
+            .state
+            .store()
+            .file_coverage_by_id(id)
+            .unwrap()
+            .unwrap()
+            .file;
+        assert_eq!((old.exists(), target.exists()), (!commit, commit));
+        assert_eq!(file.path, if commit { target } else { old });
+    }
+}
diff --git a/crates/downloader/tests/transmission.rs b/crates/downloader/tests/transmission.rs
index 7d79935..49d88e6 100644
--- a/crates/downloader/tests/transmission.rs
+++ b/crates/downloader/tests/transmission.rs
@@ -902,6 +902,28 @@ mod round9_rpc_versions {
         String::from_utf8_lossy(&buf).into_owned()
     }

+    #[test]
+    fn review048a_split_rpc_body() {
+        use std::io::Read;
+        use std::time::Duration;
+        let stub = StatefulTxStub::start(16, "split");
+        let mut stream = std::net::TcpStream::connect(stub.addr).unwrap();
+        stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
+        let body = r#"{"method":"session-get","arguments":{}}"#;
+        write!(
+            stream,
+            "POST /transmission/rpc HTTP/1.1\r\nHost: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
+            stub.addr, body.len()
+        ).unwrap();
+        std::thread::sleep(Duration::from_millis(60));
+        let write = stream.write_all(body.as_bytes());
+        let mut raw = String::new();
+        let read = stream.read_to_string(&mut raw);
+        let reply = raw.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("{}");
+        let json: serde_json::Value = serde_json::from_str(reply).unwrap();
+        assert_eq!(json["arguments"]["rpc-version"], 16, "write={write:?} read={read:?} raw={raw}");
+    }
+
     #[test]
     fn rpc_v16_applies_and_verifies_labels_after_add_and_preserves_duplicate_foreign_labels() {
         let parsed = parse_verified_torrent(SAMPLE_TORRENT).unwrap();
```
