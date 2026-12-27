# 审查复现用例与执行记录

[返回审查总览](2026-12-27-marker-detection-review-efae7f5c-index.md)

本附录保存 `efae7f5c` 的行为测试和 SDK 测试夹具。补丁只涉及 12 个测试或夹具文件，未在当前工作区应用。以下运行记录来自 `git archive` 创建的临时副本，未连接真实媒体库、机器人、下载器或网盘。新增的 21 项中，20 项触发预期失败，1 项阴性对照通过。它们对应 16 个需要修复的问题，同一问题可能有多个用例。

## 复现方式

从仓库根目录运行以下命令。先检查补丁，在独立临时目录应用一次。已包含附录代码时，各模块中同名的测试步骤只需核对断言。Rust 的两个插件子模块已通过父文件登记，包装器会为 API 用例准备 SDK 测试二进制。Web 复用已经安装的依赖。

```sh
repo="$PWD"
plan="$repo/docs/superpowers/plans/2026-12-27-marker-detection-review-efae7f5c-reproductions.md"
scratch=$(mktemp -d /tmp/cm-review-efae.XXXXXX)
git archive efae7f5c41fa8c91b0eca6d0ffd5ff767e33784d | tar -xf - -C "$scratch"
sed -n '/^```diff$/,/^```$/p' "$plan" | sed '1d;$d' > "$scratch/review.diff"
cd "$scratch" || exit 1
git apply --check --whitespace=error review.diff && git apply --whitespace=error review.diff
ln -s "$repo/web/node_modules" web/node_modules
```

分别运行各组。预期在审查版本上返回非零。检查失败位置和实际值，编译失败、夹具没有进入预期状态、测试筛选为空都不能作为复现证据。D1 的独立子进程也会打印一条结果，只按外层用例统计一次。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --offline --locked -p api --test api_suite_4 review_efae_ -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 --offline --locked -p api --test library_media_info_refresh review_efae_playback_before_auto_fingerprint_metadata -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 --offline --locked -p store --test store_suite_4 strm_transition:: -- --test-threads=4
python3 scripts/with-build-lock.py pnpm --dir web exec node --import tsx --test --test-concurrency=1 --test-name-pattern='review efae' test/plugin-ui-round32-grants.test.tsx
```

| 组 | 新增结果 | 识别失败的依据 |
|---|---|---|
| API 合并套件 | 16 项失败 | D1–D4、N2 安装和升级、N3、N4、S1、S2、R1、R2、C1 两项、C2 两项 |
| 媒体信息调度 | 1 项失败 | R3 的媒体探测顺序为 1、2 |
| Store STRM | 1 项失败 | S3 的时长、已看、播放次数、历史分别为 `None / false / 0 / true`。原有 6 项均通过 |
| Web 预检 | 2 项失败，1 项通过 | N1 删除整个目录时缺少提示，保留目录时没有误报。N2 模拟服务器按未授信返回 409，页面提示启动失败 |

**对照**　同一副本跳过新增用例，原有 API 五个相关模块 110 项、媒体信息调度 117 项、Store STRM 6 项均通过。包含新前端测试的副本通过了 `pnpm --dir web typecheck`。D1 另在隔离副本将 `then_some(Self { key })` 单独换成 `then(|| Self { key })`，同一双通道测试通过。该改动没有包含在补丁中。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --offline --locked -p api --test api_suite_4 -- --test-threads=4 --skip review_efae_ 'strm_transition::' 'catalog_refresh_unified::' 'notification_interactive::' 'process_plugin_proxy::' 'process_plugin_supervisor::'
python3 scripts/with-build-lock.py cargo test -j4 --offline --locked -p api --test library_media_info_refresh -- --test-threads=4 --skip review_efae_
python3 scripts/with-build-lock.py pnpm --dir web typecheck
```

**解释边界**　D2 在首条 ACK 被暂停且插件已离开 Enabled 后释放，验证的是旧批次的第二项。D3 通过 Store 发起隐藏后再派发，覆盖尚未开始投递的事件。D4 让重启后的夹具暂时返回 Starting，按经过的实际时间调度 6 轮，然后恢复健康。N3 直接验证一直 Starting，连续 degraded 的推断来自同一段控制流。N4 直接检查新进程的根目录快照，读池受慢文件系统影响是代码检查结果。C1 使用可控的离线 Torrent 列表，所有提交都只到测试下载器。

复验结束后，从仓库根目录以外新建的临时目录中退出，清理这次创建的目录。以下清理命令使用第一段脚本生成的变量，且限定了目录名。

```sh
cd "$repo" || exit 1
case "$scratch" in
  /tmp/cm-review-efae.??????) test -L "$scratch/web/node_modules" && unlink "$scratch/web/node_modules"
                             rm -rf -- "$scratch" ;;
esac
```

## 可应用的测试补丁

```diff
diff --git a/crates/api/tests/catalog_refresh_unified.rs b/crates/api/tests/catalog_refresh_unified.rs
index 3b2d82b..c0d29ef 100644
--- a/crates/api/tests/catalog_refresh_unified.rs
+++ b/crates/api/tests/catalog_refresh_unified.rs
@@ -1113,3 +1113,84 @@ async fn transfer_refreshes_intake_metadata_even_with_default_transfer_scrape_fa
     );
     assert!(ep_xml.contains("Ep1 v1"), "episode.nfo: {ep_xml}");
 }
+
+#[tokio::test]
+async fn review_efae_tv_keep_season_art() {
+    check_tv_refresh(true).await;
+}
+
+#[tokio::test]
+async fn review_efae_tv_adopt_without_nfo() {
+    check_tv_refresh(false).await;
+}
+
+async fn check_tv_refresh(mirror_nfo: bool) {
+    let tmp = tempfile::tempdir_in("/tmp").unwrap();
+    let mock = MockTmdb::new(1, "Returning Series");
+    let poster = Arc::new(Mutex::new(Ok(b"img-v1".to_vec())));
+    let state = make_state(tmp.path(), mock.clone(), poster.clone());
+    let app = router(state.clone());
+    let tv_dir = tmp.path().join("tv");
+    std::fs::create_dir_all(&tv_dir).unwrap();
+    let tv_show = make_media(MediaKind::Tv, "Show 200 v1", "200");
+    let ep1_path = tv_dir.join("Show/Season 1/Show - S01E01.mkv");
+    let store = state.store();
+    let lib: LibraryId = store
+        .create_library(
+            MediaKind::Tv,
+            "TV",
+            &[tv_dir.to_str().unwrap()],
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
+    run_global_catalog_refresh_job(&app).await;
+    let season = ep1_path.parent().unwrap().join("poster.jpg");
+    std::fs::write(&season, b"season-art").unwrap();
+    *mock.version.lock() = 2;
+    *poster.lock() = Ok(b"img-v2".to_vec());
+    run_global_catalog_refresh_job(&app).await;
+    if mirror_nfo {
+        assert_eq!(std::fs::read(&season).unwrap(), b"season-art");
+        assert_eq!(
+            std::fs::read(tv_dir.join("Show/poster.jpg")).unwrap(),
+            b"img-v2"
+        );
+    } else {
+        assert!(!ep1_path.with_extension("nfo").exists());
+        let eps = store
+            .adopted_episode_metadata(tv_show.id, 1, None, "zh-CN")
+            .unwrap();
+        assert_eq!(
+            eps.iter()
+                .find(|e| e.episode == 1)
+                .and_then(|e| e.title.as_deref()),
+            Some("Ep1 v2")
+        );
+    }
+}
diff --git a/crates/api/tests/library_media_info_refresh/worker.rs b/crates/api/tests/library_media_info_refresh/worker.rs
index 70408b0..afdde98 100644
--- a/crates/api/tests/library_media_info_refresh/worker.rs
+++ b/crates/api/tests/library_media_info_refresh/worker.rs
@@ -768,3 +768,75 @@ fn playback_info_returns_promptly_when_probe_fails() {
 mod intro_backoff;
 #[path = "worker/playback_deadline.rs"]
 mod playback_deadline;
+
+#[test]
+fn review_efae_playback_before_auto_fingerprint_metadata() {
+    let mut fixture = Fixture::new();
+    let ordinary = fixture.file(1);
+    let preferred = fixture.file(2);
+    bind_test_device(&fixture);
+    let observed = Arc::new(ProbeStartOrder(Mutex::new(Vec::new())));
+    fixture.state = fixture
+        .state
+        .with_probe_engines(
+            Arc::new(marker::ChromaprintEngine),
+            Arc::new(NoCapture),
+            observed.clone(),
+        )
+        .unwrap();
+    let store = fixture.state.store();
+    store
+        .set_library_intro_settings(&fixture.library, true, true)
+        .unwrap();
+    let row = store
+        .file_coverage_by_id(ordinary.file_id)
+        .unwrap()
+        .unwrap();
+    fixture
+        .state
+        .probe
+        .request_probe(&row, api::probe_manager::policy::ProbeRequestOrigin::Detail)
+        .unwrap();
+    let pref = store
+        .file_coverage_by_id(preferred.file_id)
+        .unwrap()
+        .unwrap();
+    assert_eq!(
+        fixture
+            .state
+            .probe
+            .enqueue_auto_fingerprint_for_file(&pref)
+            .unwrap(),
+        api::probe_manager::AutoFingerprintAdmission::Queued
+    );
+    let unit = store
+        .active_probe_unit_for_ledger(&preferred.file_id.to_string())
+        .unwrap()
+        .unwrap();
+    assert_eq!(unit.stage, store::ProbeDispatchStage::Metadata);
+    assert_eq!(
+        store.get_probe_job(&unit.job_id).unwrap().unwrap().kind,
+        "fingerprint_probe"
+    );
+    let app = router(fixture.state.clone());
+    tokio::runtime::Runtime::new().unwrap().block_on(async {
+        let response = app
+            .oneshot(jellyfin_playback(&fixture, 2, false))
+            .await
+            .unwrap();
+        assert_eq!(response.status(), StatusCode::OK);
+        assert!(fixture.state.probe.try_start_workers());
+        tokio::time::timeout(std::time::Duration::from_secs(5), async {
+            while observed.0.lock().len() < 2 {
+                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
+            }
+        })
+        .await
+        .unwrap();
+        fixture.state.probe.shutdown_workers().await.unwrap();
+        assert_eq!(
+            observed.0.lock().as_slice(),
+            &["Episode.2.mkv", "Episode.1.mkv"]
+        );
+    });
+}
diff --git a/crates/api/tests/notification_interactive.rs b/crates/api/tests/notification_interactive.rs
index 9b97d8c..e279f02 100644
--- a/crates/api/tests/notification_interactive.rs
+++ b/crates/api/tests/notification_interactive.rs
@@ -830,3 +830,162 @@ async fn interactive_commands_list_subs_jobs_and_trigger_checkin_with_dedupe() {

     hub.shutdown().await;
 }
+
+fn review_chat() -> (
+    tempfile::TempDir,
+    Arc<api::Store>,
+    domain::NotificationChannelId,
+    fakes::TestDeps,
+) {
+    let (_tmp, store, admin_id, _member_id, filter_id) = setup_store_and_users();
+    let ch = create_channel(
+        &store,
+        "telegram",
+        "TG",
+        CategorySubscription::default_subscription(),
+        false,
+        json!({}),
+    );
+    store
+        .upsert_notification_binding(&UpsertNotificationBinding {
+            channel_id: ch,
+            user_id: admin_id,
+            platform_user_id: "tg-admin".to_string(),
+            platform_chat_id: "chat-tg-admin".to_string(),
+            platform_thread_id: None,
+            display_name: Some("Admin".to_string()),
+            receive_notifications: true,
+            allow_interaction: true,
+        })
+        .unwrap();
+
+    let td = make_deps(store.clone(), Arc::new(PairingManager::new()), filter_id);
+    (_tmp, store, ch, td)
+}
+
+#[tokio::test]
+async fn review_efae_old_subscription_button() {
+    let (_tmp, store, ch, td) = review_chat();
+    let router = InteractiveRouter::new(td.deps);
+    router
+        .handle_inbound(inbound(ch, "s1", "tg-admin", "三体"))
+        .await
+        .unwrap();
+    let one = router
+        .handle_inbound(inbound(ch, "s2", "tg-admin", "1"))
+        .await
+        .unwrap();
+    let old = one
+        .buttons
+        .iter()
+        .flatten()
+        .find(|b| b.label == "添加订阅")
+        .unwrap();
+    let two = router
+        .handle_inbound(inbound(ch, "s3", "tg-admin", "2"))
+        .await
+        .unwrap();
+    assert!(two.text.contains("美国版"));
+    let mut msg = callback_msg(ch, "10", "tg-admin", &old.callback_data);
+    msg.thread_id = Some("thread-1".into());
+    let reply = router.handle_inbound(msg).await.unwrap();
+    assert!(
+        store.list_all_subscribes().unwrap().is_empty(),
+        "{}",
+        reply.text
+    );
+    assert!(reply.text.contains("过期"));
+}
+
+#[tokio::test]
+async fn review_efae_same_message_id_in_two_chats() {
+    let (_tmp, _store, ch, td) = review_chat();
+    let router = InteractiveRouter::new(td.deps);
+    let a = inbound(ch, "41", "tg-admin", "/help");
+    let mut b = a.clone();
+    b.chat_id = "other-chat".into();
+    let mut control = b.clone();
+    control.message_id = "40".into();
+    let expected = router.handle_inbound(control).await.unwrap();
+    assert!(!expected.text.contains("未授权"));
+    assert!(router.handle_inbound(a.clone()).await.is_some());
+    assert_eq!(
+        router
+            .handle_inbound(b)
+            .await
+            .expect("second chat was suppressed"),
+        expected
+    );
+    assert!(router.handle_inbound(a).await.is_none());
+}
+
+#[tokio::test]
+async fn review_efae_text_selection_is_thread_local() {
+    let (_tmp, _store, ch, td) = review_chat();
+    let router = InteractiveRouter::new(td.deps);
+    let results = router
+        .handle_inbound(inbound(ch, "a1", "tg-admin", "三体"))
+        .await
+        .unwrap();
+    assert!(results.text.contains("三体"));
+    let mut other = inbound(ch, "a2", "tg-admin", "2");
+    other.thread_id = Some("thread-2".into());
+    let response = router.handle_inbound(other).await.unwrap();
+    let original = router
+        .handle_inbound(inbound(ch, "a3", "tg-admin", "2"))
+        .await
+        .unwrap();
+    assert!(original.text.contains("美国版"));
+    assert!(!response.text.contains("美国版"), "{}", response.text);
+}
+
+#[tokio::test]
+async fn review_efae_old_download_button() {
+    use api::notifications::driver::BoxFuture;
+    use api::notifications::interactive::{TorrentCandidate, TorrentSearcher};
+    struct DifferentOrder(fakes::FakeTorrents);
+    impl TorrentSearcher for DifferentOrder {
+        fn search<'a>(
+            &'a self,
+            query: &'a str,
+            limit: usize,
+        ) -> BoxFuture<'a, Result<Vec<TorrentCandidate>, String>> {
+            Box::pin(async move {
+                let mut rows = self.0.search(query, limit).await?;
+                if query.contains("美国版") {
+                    rows.reverse();
+                }
+                Ok(rows)
+            })
+        }
+    }
+    let (_tmp, _store, ch, mut td) = review_chat();
+    td.deps.torrent_search = Arc::new(DifferentOrder(fakes::FakeTorrents::sample()));
+    let router = InteractiveRouter::new(td.deps);
+    for (id, text) in [("d1", "三体"), ("d2", "1")] {
+        router
+            .handle_inbound(inbound(ch, id, "tg-admin", text))
+            .await
+            .unwrap();
+    }
+    let first = router
+        .handle_inbound(inbound(ch, "d3", "tg-admin", "d"))
+        .await
+        .unwrap();
+    let old = first.buttons[0][0].callback_data.clone();
+    assert!(first.buttons[0][0].label.contains("MTeam"));
+    router
+        .handle_inbound(inbound(ch, "d4", "tg-admin", "2"))
+        .await
+        .unwrap();
+    let second = router
+        .handle_inbound(inbound(ch, "d5", "tg-admin", "d"))
+        .await
+        .unwrap();
+    assert!(second.buttons[0][0].label.contains("CHDBits"));
+    let mut msg = callback_msg(ch, "d6", "tg-admin", &old);
+    msg.thread_id = Some("thread-1".into());
+    let reply = router.handle_inbound(msg).await.unwrap();
+    assert!(td.downloader.submitted.lock().is_empty(), "{}", reply.text);
+    assert!(reply.text.contains("过期"));
+}
diff --git a/crates/api/tests/process_plugin_proxy/review_efae.rs b/crates/api/tests/process_plugin_proxy/review_efae.rs
new file mode 100644
index 0000000..6ec1fbb
--- /dev/null
+++ b/crates/api/tests/process_plugin_proxy/review_efae.rs
@@ -0,0 +1,429 @@
+use super::*;
+use api::plugins::process::ProcessPluginState;
+use store::plugin_events::{EmitOutboxEventInput, OutboxDb, OutboxDeliveryStatus};
+
+fn add_root(env: &ProxyEnv, name: &str) -> String {
+    let root = env.dir.path().join(name);
+    std::fs::create_dir_all(&root).unwrap();
+    env.state
+        .store()
+        .create_library(
+            MediaKind::Movie,
+            name,
+            &[root.to_str().unwrap()],
+            "everyone",
+            false,
+            &[],
+        )
+        .unwrap()
+        .id
+}
+
+fn emit(env: &ProxyEnv, id: &str, lib: &str, ts: i64) {
+    let media = domain::MediaId::new().to_string();
+    env.state
+        .store()
+        .emit_outbox_event(
+            OutboxDb::Library,
+            &EmitOutboxEventInput {
+                event_id: id.into(),
+                schema_version: 1,
+                event_domain: "transfer".into(),
+                event_kind: "transfer.completed".into(),
+                entity_type: "media".into(),
+                entity_id: media.clone(),
+                entity_sequence: None,
+                entity_revision: 1,
+                cause_id: format!("transfer:{id}"),
+                subject: "system".into(),
+                site_id: None,
+                subscribe_id: None,
+                library_id: Some(lib.into()),
+                handles_json: json!([media]).to_string(),
+                payload_json: json!({"media_id":media,"library_id":lib,"relative_path":"Demo.mkv",
+            "file_count":1,"total_bytes":100,"is_strm":true})
+                .to_string(),
+                occurred_at: ts,
+                created_at: ts,
+            },
+        )
+        .unwrap();
+}
+
+async fn debug(env: &ProxyEnv, method: &str, path: &str) -> Value {
+    let (st, _, bytes) = env
+        .send_raw(
+            Request::builder()
+                .method(method)
+                .uri(format!(
+                    "/api/v1/plugins/{PLUGIN_ID}/endpoints/debug/{path}"
+                ))
+                .header("authorization", format!("Bearer {ADMIN_TOKEN}"))
+                .body(Body::empty())
+                .unwrap(),
+        )
+        .await;
+    assert!(st.is_success(), "{st}");
+    if bytes.is_empty() {
+        Value::Null
+    } else {
+        serde_json::from_slice(&bytes).unwrap()
+    }
+}
+
+#[tokio::test]
+async fn review_efae_removal_before_dispatch() {
+    let env = ProxyEnv::new().await;
+    let a = add_root(&env, "Removed");
+    let b = add_root(&env, "Active");
+    env.install_grant_and_enable().await;
+    let t = 1_700_000_000_000;
+    emit(&env, "removed-a", &a, t);
+    emit(&env, "active-b", &b, t + 1);
+    env.state.store().begin_library_removal(&a).unwrap();
+    assert!(!env.state.store().library_accepts_work(&a).unwrap());
+    for dt in [100, 200] {
+        let _ = api::drain_plugin_events_for_test(&env.state, t + dt).await;
+    }
+    let events = debug(&env, "GET", "events").await;
+    env.state.plugins().process_supervisor().stop_all().await;
+    let items = events.as_array().unwrap();
+    assert!(
+        items.iter().any(|e| e["event_id"] == "active-b"),
+        "{events}"
+    );
+    assert!(
+        !items.iter().any(|e| e["event_id"] == "removed-a"),
+        "{events}"
+    );
+}
+
+#[tokio::test]
+async fn review_efae_roots_after_crash() {
+    let env = ProxyEnv::new().await;
+    let a = add_root(&env, "Old");
+    env.install_grant_and_enable().await;
+    let before = debug(&env, "GET", "roots").await;
+    assert!(
+        before
+            .as_array()
+            .unwrap()
+            .iter()
+            .any(|v| v["library_id"] == a)
+    );
+    let b = add_root(&env, "New");
+    env.state.store().begin_library_removal(&a).unwrap();
+    let sup = env.state.plugins().process_supervisor().clone();
+    let first = sup.status(PLUGIN_ID).pid.unwrap();
+    debug(&env, "POST", "exit").await;
+    tokio::time::timeout(Duration::from_secs(20), async {
+        loop {
+            let status = sup.status(PLUGIN_ID);
+            if status.state == ProcessPluginState::Ready && status.pid.is_some_and(|p| p != first) {
+                break;
+            }
+            tokio::time::sleep(Duration::from_millis(50)).await;
+        }
+    })
+    .await
+    .unwrap();
+    let after = debug(&env, "GET", "roots").await;
+    sup.stop_all().await;
+    let roots = after.as_array().unwrap();
+    assert!(
+        roots.iter().any(|v| v["library_id"] == b),
+        "{before} -> {after}"
+    );
+    assert!(!roots.iter().any(|v| v["library_id"] == a), "{after}");
+}
+
+#[tokio::test]
+async fn review_efae_backoff_preserves_delivery_budget() {
+    let env = ProxyEnv::new().await;
+    let lib = add_root(&env, "Pending");
+    env.install_grant_and_enable().await;
+    let sup = env.state.plugins().process_supervisor().clone();
+    let marker = api::plugins::process::plugin_data_dir(env.state.store().data_dir(), PLUGIN_ID)
+        .join("review-starting");
+    std::fs::write(&marker, b"1").unwrap();
+    let old_pid = sup.status(PLUGIN_ID).pid.unwrap();
+    debug(&env, "POST", "exit").await;
+    tokio::time::timeout(Duration::from_secs(17), async {
+        loop {
+            let st = sup.status(PLUGIN_ID);
+            if st.state == ProcessPluginState::Starting && st.pid.is_some_and(|pid| pid != old_pid)
+            {
+                break;
+            }
+            tokio::time::sleep(Duration::from_millis(20)).await;
+        }
+    })
+    .await
+    .unwrap();
+    let t = 1_700_000_000_000;
+    emit(&env, "waiting", &lib, t);
+    let started = std::time::Instant::now();
+    for _ in 0..=5 {
+        let _ =
+            api::drain_plugin_events_for_test(&env.state, t + started.elapsed().as_millis() as i64)
+                .await;
+        tokio::time::sleep(Duration::from_millis(1050)).await;
+    }
+    let waiting = env
+        .state
+        .store()
+        .get_delivery_receipt(OutboxDb::Library, "waiting", PLUGIN_ID)
+        .unwrap()
+        .unwrap();
+    assert_eq!(sup.status(PLUGIN_ID).state, ProcessPluginState::Starting);
+    std::fs::remove_file(&marker).unwrap();
+    sup.wait_ready(PLUGIN_ID, Duration::from_secs(10))
+        .await
+        .unwrap();
+    let _ = api::drain_plugin_events_for_test(&env.state, t + 30_000).await;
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
+async fn enqueue(env: &ProxyEnv, value: Value) {
+    let (st, _, _) = env
+        .send_raw(
+            Request::post(format!(
+                "/api/v1/plugins/{PLUGIN_ID}/endpoints/debug/enqueue-action"
+            ))
+            .header("authorization", format!("Bearer {ADMIN_TOKEN}"))
+            .header("content-type", "application/json")
+            .body(Body::from(value.to_string()))
+            .unwrap(),
+        )
+        .await;
+    assert!(st.is_success(), "{st}");
+}
+
+#[tokio::test]
+async fn review_efae_disable_mid_page() {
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
+    enqueue(
+        &env,
+        json!({"action_id":"review-hold","kind":"library_refresh",
+        "paths":["/tmp/unmatched-review-hold/F.strm"]}),
+    )
+    .await;
+    enqueue(&env, json!({"action_id":"late-replace","kind":"replace_with_strm",
+        "library_id":lib_id,"file_id":file_id.to_string(),"file_revision":published.version.revision,
+        "source_version":published.version.source_version,"relative_path":"Demo.mkv",
+        "strm_url":"http://127.0.0.1:18765/api/v1/plugins/cm.fixture/public/play/redirect",
+        "delete_local":true,"expected_size_bytes":11})).await;
+    let pdata = api::plugins::process::plugin_data_dir(store.data_dir(), PLUGIN_ID);
+    let st = env.state.clone();
+    let task = tokio::spawn(async move {
+        api::plugins::process::action_consumer::drain_pending_actions(&st, PLUGIN_ID).await
+    });
+    tokio::time::timeout(Duration::from_secs(3), async {
+        while !pdata.join("review-entered").exists() {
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
+        std::fs::write(pdata.join("review-release"), b"1").unwrap();
+    };
+    let ((status, reply), _) = tokio::join!(disable, release);
+    let _ = task.await.unwrap();
+    env.state.plugins().process_supervisor().stop_all().await;
+    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
+    assert_eq!(reply["data"]["state"], "succeeded", "{reply}");
+    assert!(
+        store
+            .get_action_receipt(PLUGIN_ID, "review-hold")
+            .unwrap()
+            .is_some()
+    );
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
+async fn wait_marker(path: &std::path::Path) {
+    tokio::time::timeout(Duration::from_secs(3), async {
+        while !path.exists() {
+            tokio::time::sleep(Duration::from_millis(10)).await;
+        }
+    })
+    .await
+    .unwrap_or_else(|_| panic!("marker missing: {}", path.display()));
+}
+
+// Isolate a synchronous lock regression from all other tests in this binary.
+#[tokio::test]
+async fn review_efae_duplicate_action() {
+    use api::plugins::process::action_consumer::{drain_pending_actions, spawn_action_loop};
+    const CHILD: &str = "CM_REVIEW_DUPLICATE_CHILD";
+    if std::env::var_os(CHILD).is_none() {
+        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
+            .args([
+                "--exact",
+                "process_plugin_proxy::review_efae::review_efae_duplicate_action",
+                "--nocapture",
+            ])
+            .env(CHILD, "1")
+            .spawn()
+            .unwrap();
+        let deadline = std::time::Instant::now() + Duration::from_secs(40);
+        while child.try_wait().unwrap().is_none() {
+            if std::time::Instant::now() > deadline {
+                let _ = child.kill();
+                let _ = child.wait();
+                panic!("isolated test did not exit");
+            }
+            tokio::time::sleep(Duration::from_millis(50)).await;
+        }
+        assert!(
+            child.wait().unwrap().success(),
+            "isolated duplicate delivery failed"
+        );
+        return;
+    }
+    let env = ProxyEnv::new().await;
+    let lib = add_root(&env, "Dup");
+    let folder = env.dir.path().join("Dup/Title");
+    std::fs::create_dir_all(&folder).unwrap();
+    env.install_with_refresh_grant(true).await;
+    let store = env.state.store();
+    let data = api::plugins::process::plugin_data_dir(store.data_dir(), PLUGIN_ID);
+    let markers = data.clone();
+    let state = env.state.clone();
+    let (tx, rx) = tokio::sync::oneshot::channel();
+    // The host supervisor stays on the test runtime, independent of the consumer.
+    let consumer = std::thread::spawn(move || {
+        tokio::runtime::Builder::new_current_thread()
+            .enable_all()
+            .build()
+            .unwrap()
+            .block_on(async {
+                let watcher = spawn_action_loop(state.clone());
+                wait_marker(&markers.join("review-entered")).await;
+                let result = drain_pending_actions(&state, PLUGIN_ID).await;
+                let _ = tx.send(result);
+                wait_marker(&markers.join("review-acked")).await;
+                watcher.abort();
+            });
+    });
+    wait_marker(&data.join("review-stream")).await;
+    enqueue(
+        &env,
+        json!({"action_id":"review-hold", "kind":"library_refresh",
+        "paths":[folder.join("Title.strm")]}),
+    )
+    .await;
+    wait_marker(&data.join("review-polled")).await;
+    let poll = tokio::time::timeout(Duration::from_secs(2), rx).await;
+    std::fs::write(data.join("review-release"), b"1").unwrap();
+    wait_marker(&data.join("review-acked")).await;
+    env.state.plugins().process_supervisor().stop_all().await;
+    assert!(
+        store
+            .get_action_receipt(PLUGIN_ID, "review-hold")
+            .unwrap()
+            .is_some()
+    );
+    assert_eq!(store.scan_operations_for_library(&lib).unwrap().len(), 1);
+    assert_eq!(
+        poll.expect("poll blocked after SDK returned the unacknowledged SSE action")
+            .unwrap()
+            .unwrap(),
+        1
+    );
+    consumer.join().unwrap();
+}
diff --git a/crates/api/tests/process_plugin_proxy.rs b/crates/api/tests/process_plugin_proxy.rs
index cf309e8..d26f76c 100644
--- a/crates/api/tests/process_plugin_proxy.rs
+++ b/crates/api/tests/process_plugin_proxy.rs
@@ -2870,3 +2870,6 @@ async fn review_fcd_proxy_conflicting_action_id_interleave() {

 #[path = "process_plugin_proxy/f7_replay.rs"]
 mod f7_replay;
+
+#[path = "process_plugin_proxy/review_efae.rs"]
+mod review_efae;
diff --git a/crates/api/tests/process_plugin_supervisor/review_efae.rs b/crates/api/tests/process_plugin_supervisor/review_efae.rs
new file mode 100644
index 0000000..c562238
--- /dev/null
+++ b/crates/api/tests/process_plugin_supervisor/review_efae.rs
@@ -0,0 +1,103 @@
+use super::*;
+#[tokio::test]
+async fn review_efae_starting_must_time_out() {
+    let (_pkg, bin_sha, platform) = build_process_fixture_package();
+    let env = TestEnv::new().await;
+    let store = env.state.store();
+    let data_dir = store.data_dir();
+    let binary = data_dir.join("health-fixture");
+    std::fs::copy(fixture_binary_path(), &binary).unwrap();
+    let spec = api::plugins::process::ProcessPluginSpec {
+        plugin_id: PLUGIN_ID.into(),
+        version: "0.1.0".into(),
+        generation: 1,
+        package_hash: "a".repeat(64),
+        binary_path: binary,
+        binary_sha256: bin_sha,
+        platform: platform.into(),
+        host_data_dir: data_dir.to_path_buf(),
+        plugin_data_dir: plugin_data_dir(data_dir, PLUGIN_ID),
+        socket_path: compute_socket_path(data_dir, PLUGIN_ID),
+        config_json: "{}".into(),
+        libraries_json: "[]".into(),
+        writable_dirs_json: "{}".into(),
+        startup_timeout: Duration::from_secs(1),
+        graceful_shutdown_timeout: Duration::from_secs(5),
+        health_path: "/healthz".into(),
+        max_restart_attempts: 1,
+        log_dir: api::plugins::process::plugin_log_dir(data_dir),
+        log_level: "info".into(),
+    };
+
+    std::fs::create_dir_all(&spec.plugin_data_dir).unwrap();
+    std::fs::write(spec.plugin_data_dir.join("review-starting"), b"1").unwrap();
+    let sup = env.state.plugins().process_supervisor().clone();
+    sup.start_plugin(spec, true, true, Arc::new(|| Ok(())))
+        .await
+        .unwrap();
+    let _ = sup.wait_ready(PLUGIN_ID, Duration::from_secs(4)).await;
+    let st = sup.status(PLUGIN_ID);
+    sup.stop_all().await;
+    assert_eq!(st.state, ProcessPluginState::Degraded, "{st:?}");
+    assert!(st.pid.is_none());
+}
+
+fn assert_process_preview(p: &Value, sha: &str, platform: &str) {
+    assert_eq!(p["runtime"], "process");
+    let info = &p["process_preview"];
+    assert_eq!(info["platform"], platform);
+    assert_eq!(info["binary_sha256"], sha);
+    assert_eq!(info["writable_dir_slots"], json!([]));
+    assert!(
+        info["public_routes"]
+            .as_array()
+            .unwrap()
+            .iter()
+            .any(|r| r["path"] == "/play/*"
+                && r["method"] == "GET"
+                && r["allow_external_redirect"] == true)
+    );
+}
+
+#[tokio::test]
+async fn review_efae_process_preview_install() {
+    let env = TestEnv::new().await;
+    let (pkg, sha, platform) = build_process_fixture_package();
+    let uid = env.upload_package(&pkg).await;
+    let (status, body) = env
+        .post_json(
+            "/api/v1/plugin-installations/prepare",
+            "\"0\"",
+            "preview",
+            json!({ "upload_id": uid }),
+        )
+        .await;
+    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
+    assert_process_preview(&body["data"]["result"], &sha, platform);
+}
+
+#[tokio::test]
+async fn review_efae_process_preview_upgrade() {
+    let env = TestEnv::new().await;
+    let (old, _, _) = build_process_fixture_package();
+    let (new, sha, platform) = build_process_fixture_package_version("0.2.0");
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
+    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
+    let prep = &body["data"]["result"];
+    assert_eq!(
+        prep["state_diff"]["reset_preview"]["removes_private_data"],
+        true
+    );
+    assert_process_preview(prep, &sha, platform);
+}
diff --git a/crates/api/tests/process_plugin_supervisor.rs b/crates/api/tests/process_plugin_supervisor.rs
index 39b6660..c68dfff 100644
--- a/crates/api/tests/process_plugin_supervisor.rs
+++ b/crates/api/tests/process_plugin_supervisor.rs
@@ -2977,3 +2977,6 @@ async fn review_70_preserve_controls() {
         gen2
     );
 }
+
+#[path = "process_plugin_supervisor/review_efae.rs"]
+mod review_efae;
diff --git a/crates/api/tests/strm_transition/f7_controls.rs b/crates/api/tests/strm_transition/f7_controls.rs
index 48fde5e..0c53018 100644
--- a/crates/api/tests/strm_transition/f7_controls.rs
+++ b/crates/api/tests/strm_transition/f7_controls.rs
@@ -898,3 +898,34 @@ fn review_0da_real_reassignment() {
     assert!(target.exists());
     assert!(s.list_pending_strm_fact_rewrites(10).unwrap().is_empty());
 }
+
+#[test]
+fn review_efae_rename_during_fact_rewrite() {
+    let fix = PresenceFixture::new();
+    let (fid, old, target) = committed_for_review(&fix);
+    let s = fix.state.store();
+    let file = s.file_coverage_by_id(fid).unwrap().unwrap().file;
+    let sid = "a227ac29-97e2-4ab1-9855-735b9d587335";
+    insert_movie_subscribe(&s, file.library_id, file.media_id, sid, "active", &old, 88);
+    s.confirm_committed_strm_transition("tx-staged-ctrl", true, false)
+        .unwrap();
+    assert_eq!(s.list_pending_strm_fact_rewrites(10).unwrap().len(), 1);
+    let dest = target.with_file_name("Moved.strm");
+    let result = s.begin_file_rename(fid, &file.version, &target, &dest, 2000);
+    let blocked = matches!(&result, Err(store::StoreError::Protected(_)));
+    if let Ok(request) = result {
+        let _ = s.apply_file_rename(&request, 2001).unwrap();
+    }
+    api::strm_transition::drain_strm_fact_rewrites(&fix.state).unwrap();
+    if blocked {
+        let request = s
+            .begin_file_rename(fid, &file.version, &target, &dest, 2002)
+            .unwrap();
+        let _ = s.apply_file_rename(&request, 2003).unwrap();
+    }
+    let facts = s.load_subscribe_facts(sid.parse().unwrap()).unwrap();
+    let fact = facts.get(None, None).expect("lost movie fact after rename");
+    assert_eq!(fact.path.as_deref(), dest.to_str());
+    assert_eq!(fact.score, 88);
+    assert!(blocked, "rename must wait for the pending STRM rewrite");
+}
diff --git a/crates/api/tests/strm_transition.rs b/crates/api/tests/strm_transition.rs
index 0edec0b..1914e5e 100644
--- a/crates/api/tests/strm_transition.rs
+++ b/crates/api/tests/strm_transition.rs
@@ -280,9 +280,22 @@ fn active_local_playback_defers_unlink_until_session_ends_without_burning_attemp

 #[test]
 fn replace_with_strm_rewrites_subscribe_fact_paths_and_defers_until_real_stop_event() {
+    check_deferred_with_scan(false);
+}
+
+#[test]
+fn review_efae_scan_during_deferred_delete() {
+    check_deferred_with_scan(true);
+}
+
+fn check_deferred_with_scan(scan: bool) {
     let fix = PresenceFixture::new();
-    let (lib_id, file_id, mkv_path, _dl_src, size) =
-        seed_local_movie(&fix, "SubMovie/SubMovie.mkv", false);
+    let rel = if scan {
+        "SubMovie (2024)/SubMovie (2024).mkv"
+    } else {
+        "SubMovie/SubMovie.mkv"
+    };
+    let (lib_id, file_id, mkv_path, _dl_src, size) = seed_local_movie(&fix, rel, false);
     let store = fix.state.store();
     let cov = store.file_coverage_by_id(file_id).unwrap().unwrap();
     let user_id = UserId::new();
@@ -359,14 +372,7 @@ fn replace_with_strm_rewrites_subscribe_fact_paths_and_defers_until_real_stop_ev
     let outcome = rt
         .block_on(replace_with_strm(
             &fix.state,
-            current_req(
-                &fix,
-                lib_id,
-                "SubMovie/SubMovie.mkv",
-                STRM_URL.into(),
-                true,
-                Some(size),
-            ),
+            current_req(&fix, lib_id, rel, STRM_URL.into(), true, Some(size)),
         ))
         .unwrap();
     assert!(matches!(
@@ -391,6 +397,34 @@ fn replace_with_strm_rewrites_subscribe_fact_paths_and_defers_until_real_stop_ev
         .unwrap();
     assert_eq!(fact_path, expected_strm);
     drop(sub_db);
+    let mut duplicate = None;
+    if scan {
+        let other = fix.root.join("Other (2025)/Other (2025).mkv");
+        std::fs::create_dir_all(other.parent().unwrap()).unwrap();
+        std::fs::write(&other, b"fake-video-bytes-for-strm-transition").unwrap();
+        rt.block_on(fix.scan_and_wait_completed(&fix.library_id));
+        assert!(
+            store
+                .file_coverage_by_path(other.to_str().unwrap())
+                .unwrap()
+                .is_some(),
+            "expected the other movie to be scanned"
+        );
+        let shadow = store
+            .file_coverage_by_path(mkv_path.to_str().unwrap())
+            .unwrap();
+        duplicate = shadow.map(|c| c.file.file_id);
+        assert_eq!(
+            store
+                .file_coverage_by_path(&expected_strm)
+                .unwrap()
+                .unwrap()
+                .file
+                .file_id,
+            file_id
+        );
+        assert!(mkv_path.is_file());
+    }

     let stopped = store::playback::BoundPlaybackEvent {
         event_sequence: Some(2),
@@ -410,8 +444,8 @@ fn replace_with_strm_rewrites_subscribe_fact_paths_and_defers_until_real_stop_ev
             .unwrap();
     }
     api::strm_transition::retry_queued_deletions_for_test(&fix.state).unwrap();
-    assert!(!mkv_path.exists());
-    assert!(store.list_pending_file_deletions().unwrap().is_empty());
+    let pending = store.list_pending_file_deletions().unwrap().len();
+    assert_eq!((duplicate, mkv_path.exists(), pending), (None, false, 0));
 }

 #[test]
diff --git a/crates/store/tests/strm_transition.rs b/crates/store/tests/strm_transition.rs
index 313bbd8..4b744ad 100644
--- a/crates/store/tests/strm_transition.rs
+++ b/crates/store/tests/strm_transition.rs
@@ -473,6 +473,15 @@ fn strm_transition_preserves_locked_and_auto_file_markers_and_chapter_tasks() {

 #[test]
 fn direct_play_and_live_session_survive_strm_transition_and_close_cleanly() {
+    check_direct_play_stop(false);
+}
+
+#[test]
+fn review_efae_stop_after_strm_without_duration() {
+    check_direct_play_stop(true);
+}
+
+fn check_direct_play_stop(omit_duration: bool) {
     let tmp = tempfile::tempdir().unwrap();
     let data_dir = tmp.path().join("data");
     let store = Store::open(&data_dir).unwrap();
@@ -583,7 +592,12 @@ fn direct_play_and_live_session_survive_strm_transition_and_close_cleanly() {

     let stopped = store::playback::BoundPlaybackEvent {
         event_sequence: Some(2),
-        position_ms: Some(300_000),
+        position_ms: Some(if omit_duration { 5_200_000 } else { 300_000 }),
+        duration_ms: if omit_duration {
+            None
+        } else {
+            playing.duration_ms
+        },
         paused: true,
         event_type: store::playback::PlaybackEventType::Stopped,
         ..playing
@@ -598,6 +612,26 @@ fn direct_play_and_live_session_survive_strm_transition_and_close_cleanly() {
         "session must be closed after Stopped event"
     );

+    if omit_duration {
+        let unit = store
+            .unit_state(user_id, media.id, -1, -1)
+            .unwrap()
+            .unwrap();
+        let logs = store
+            .list_logs(10, None, None, None, 1010, Some(user_id))
+            .unwrap();
+        assert_eq!(logs.len(), 1);
+        assert_eq!(
+            (
+                unit.duration_ms,
+                unit.played,
+                unit.play_count,
+                logs[0].completed
+            ),
+            (Some(5_400_000), true, 1, true)
+        );
+        return;
+    }
     let conn = Connection::open(data_dir.join("library.db")).unwrap();
     let (res_rev, res_src, pos): (i64, String, i64) = conn
         .query_row(
diff --git a/sdk/process-fixture/src/main.rs b/sdk/process-fixture/src/main.rs
index 84fe926..f91ca1c 100644
--- a/sdk/process-fixture/src/main.rs
+++ b/sdk/process-fixture/src/main.rs
@@ -35,7 +35,10 @@ async fn main() {
         library_roots_json,
         events: Arc::new(tokio::sync::Mutex::new(Vec::new())),
     };
-    let hub_router = state.hub.router();
+    let hub_router = state
+        .hub
+        .router()
+        .layer(axum::middleware::from_fn(review_barrier));
     let router = Router::new()
         .route("/healthz", get(health))
         .route("/health", get(health))
@@ -118,10 +121,11 @@ async fn bad_redirect(
 }

 async fn health(State(state): State<FixtureState>) -> Json<HealthResponse> {
-    Json(HealthResponse::ok(
-        state.version,
-        state.active_jobs.load(Ordering::Relaxed),
-    ))
+    let mut reply = HealthResponse::ok(state.version, state.active_jobs.load(Ordering::Relaxed));
+    if std::path::Path::new("review-starting").exists() {
+        reply.status = crawler_process_plugin_sdk::HealthStatus::Starting;
+    }
+    Json(reply)
 }

 async fn receive_event(
@@ -216,3 +220,26 @@ async fn play_stream(headers: HeaderMap) -> Response {
     )
         .into_response()
 }
+
+async fn review_barrier(request: axum::extract::Request, next: axum::middleware::Next) -> Response {
+    use std::path::Path;
+    let route = request.uri().path().to_owned();
+    if route == "/actions/review-hold/ack" {
+        std::fs::write("review-entered", b"1").unwrap();
+        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
+        while !Path::new("review-release").exists() && std::time::Instant::now() < deadline {
+            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
+        }
+    }
+    let response = next.run(request).await;
+    if route == "/actions/stream" {
+        std::fs::write("review-stream", b"1").unwrap();
+    }
+    if route == "/actions/pending" && Path::new("review-entered").exists() {
+        std::fs::write("review-polled", b"1").unwrap();
+    }
+    if route == "/actions/review-hold/ack" && response.status().is_success() {
+        std::fs::write("review-acked", b"1").unwrap();
+    }
+    response
+}
diff --git a/web/test/plugin-ui-round32-grants.test.tsx b/web/test/plugin-ui-round32-grants.test.tsx
index 55e90f9..f03c8d3 100644
--- a/web/test/plugin-ui-round32-grants.test.tsx
+++ b/web/test/plugin-ui-round32-grants.test.tsx
@@ -777,3 +777,62 @@ for (const mode of ["unrelated remote", "in-flight", "failed switch", "already l
     }
   });
 }
+
+for (const removes of [true, false]) {
+  test("review efae private directory removal " + removes, () => {
+    const preview = { kv_entries: 0, blob_entries: 0, kv_bytes: 0, blob_bytes: 0,
+      state_revision: 1, removes_private_data: removes };
+    const base = upgradePreparation();
+    const prep = upgradePreparation({ state_policy: "reset",
+      state_diff: { ...base.state_diff, reset_preview: preview },
+      impact: { ...base.impact, resets_state: true } });
+    try {
+      render(<PluginGrantReview prep={prep} source="本地包" busy={false} error={null}
+        onCancel={() => {}} onConfirm={() => {}} />);
+      assert.equal(Boolean(screen.queryByText(/删除整个进程插件私有目录/)), removes);
+      assert.ok(screen.getByText(/清空 KV 0 项/));
+    } finally {
+      cleanup();
+    }
+  });
+}
+
+test("review efae new process package needs separate trust", async (t) => {
+  const orig = globalThis.fetch;
+  t.after(() => { globalThis.fetch = orig; });
+  const prep = { ...upgradePreparation({
+    impact: { requires_reauth: false, requires_drain: true, resets_state: false, summary: "升级" },
+  }), runtime: "process" as const, process_preview: { platform: "darwin-arm64", binary_sha256: "a".repeat(64), writable_dir_slots: [], public_routes: [] } };
+  const detail = { ...makeSummary({ runtime: "process", enabled: false, package_hash: prep.package_hash, version: prep.version, lifecycle: "disabled",
+    revision: 18, generation: 3 }), task_count: 0 };
+  const receipt = { plugin_id: detail.id, package_hash: detail.package_hash, version: detail.version,
+    revision: detail.revision, generation: detail.generation };
+
+  let switched = false;
+  globalThis.fetch = async (input, init) => {
+    const url = String(input);
+    if (url.endsWith("/upgrade")) {
+      assert.deepEqual(JSON.parse(String(init?.body)).expected_tasks, []);
+      switched = true;
+      return jsonResp({ operation_id: "switch", state: "succeeded", result: receipt }, 202);
+    }
+    if (url.endsWith("/plugins/cm.checkin") && !switched) return jsonResp({
+      ...makeSummary({ enabled: true, lifecycle: "enabled", revision: 15, generation: 1 }), task_count: 0,
+    });
+    if (url.endsWith("/plugins/cm.checkin")) return jsonResp(detail);
+    if (url.endsWith("/process/status")) return jsonResp({ status: { state: "stopped" }, trust: {
+      platform: "darwin-arm64", binary_sha256: "a".repeat(64), package_sha256: prep.package_hash, trusted: false,
+    }});
+    if (url.endsWith("/enable")) return jsonResp({ code: "plugin.process_trust_required", message: "administrator must grant process execution trust" }, 409);
+    if (url.includes("/tasks?")) return jsonResp([]);
+    throw new Error("Unexpected " + url);
+  };
+  const result = await runPreparedInstallOrUpgrade({
+    installPrep: null, upgradePrep: prep, upgradeBaseRev: 15, selectedGrantKeys: new Set(),
+    reauthPassword: "", autoEnable: true,
+  });
+  assert.equal(result.upgraded, true);
+  assert.equal(detail.enabled, false);
+  assert.doesNotMatch(result.enableWarning ?? "", /启动失败/);
+  assert.match(result.enableWarning ?? "", /进程执行信任/);
+});
```
