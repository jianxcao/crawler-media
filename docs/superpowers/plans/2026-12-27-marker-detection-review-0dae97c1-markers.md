# 电影刷新章节时保留已同步的 TheIntroDB 标记 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 刷新电影的实体章节后，保留当前文件版本已经同步的片头与片尾，直到有明确的标记更新或清除操作。

**Architecture:** 把实体章节缓存失效与正式标记的删除分开。沿用已有的文件版本校验、Library 发布检查和正式标记叠加逻辑，电影的 TheIntroDB 更新仍走显式同步入口。

**Tech Stack:** Rust 2024、Axum、Tokio、SQLite、Cargo 集成测试和回环 HTTP 桩。

**Spec:** [`docs/api-contracts/self.md:49`](../../../docs/api-contracts/self.md#L49)、[`docs/api-contracts/self.md:51`](../../../docs/api-contracts/self.md#L51)、[`docs/api-contracts/self.md:53`](../../../docs/api-contracts/self.md#L53)、[`docs/adr/0008-sqlite-system-of-record.md`](../../../docs/adr/0008-sqlite-system-of-record.md)。

## Global Constraints

- 审查范围为 `origin/main@92eab65f` 到 `feat/marker-detection@0dae97c1`。本文仅供后续实施，开发文档留在本地。项目未上线，直接修改目标设计，不引入升级、迁移或兼容逻辑。
- SQLite 是唯一事实来源。每库单写者，读取走对应读池。写前复查准入，事务内只执行必要数据库操作。不得嵌套 writer 或持锁跨 `.await`、文件或网络 IO。跨库操作必须可重放。
- 保持媒体信息 worker 和远程读取并发默认各 1、可调 1–8。远程读取间隔默认 500 ms、可调 0–60000 ms。插件不使用密钥，保留包与资产 SHA-256、管理员鉴权、按包授权、权限检查及宿主管理的 Site 凭据隔离。
- 生产 Rust 文件最多 800 行，函数最多 120 行，测试文件最多 3000 行。先写公开行为测试，避免断言 SQL 文本、内部调用次数和固定时序。只用本地夹具，测试环境允许回环监听和子进程，普通构建最多两组同时运行。临时文件放在 `/tmp`，用后删除。

## Review Focus

1. 本地电影没有内嵌章节时，刷新后仍能从播放章节中找到片头和片尾。
2. 探测失败或 STRM 没有实体章节时，已同步标记仍有效，刷新不触发远程音频读取。
3. 人工锁定和显式更新有各自的写入规则，刷新不能绕过锁定。
4. 换源后不能把旧版本的标记叠加到新内容。
5. 本地电影只有来自实体章节的旧标记时，仍能按原规则重新提取章节。

---

## 复现准备

附录只追加一项用例到 [`crates/api/tests/marker_standalone_control/review_fixes.rs`](../../../crates/api/tests/marker_standalone_control/review_fixes.rs)，沿用 [`crates/api/tests/api_suite_4.rs:44`](../../../crates/api/tests/api_suite_4.rs#L44)。审查时在隔离副本复用当前提交的 Cargo 产物，用 `rustc --test` 编译该模块。两轮均在最后的标记断言失败。下面给出实施时使用的正式测试入口。

- [ ] 从仓库根目录核对并应用一次测试补丁。已应用时跳过。

```sh
plan="docs/superpowers/plans/2026-12-27-marker-detection-review-0dae97c1-markers.md"
extract_marker_review_tests() {
    sed -n '/^```diff$/,/^```$/p' "$plan" | sed '1d;$d'
}
extract_marker_review_tests | git apply --check --whitespace=error - &&
    extract_marker_review_tests | git apply --whitespace=error -
```

### Task 1 · P2 电影刷新后正式标记消失

**Files:**
- Modify: [`crates/api/src/marker_resolver.rs:140`](../../../crates/api/src/marker_resolver.rs#L140) 的 `clear_for_refresh`。保留 [`crates/api/src/marker_resolver.rs:404`](../../../crates/api/src/marker_resolver.rs#L404) 对并发写入的保护。
- Test: [`crates/api/tests/marker_standalone_control/review_fixes.rs:652`](../../../crates/api/tests/marker_standalone_control/review_fixes.rs#L652)，复用已有电影、时长和 TheIntroDB 夹具。
- Read: [`crates/api/src/http/marker_control/detect.rs:159`](../../../crates/api/src/http/marker_control/detect.rs#L159)、[`crates/api/src/http/library_chapters/refresh.rs:61`](../../../crates/api/src/http/library_chapters/refresh.rs#L61)、[`crates/api/src/theintrodb_lookup.rs:94`](../../../crates/api/src/theintrodb_lookup.rs#L94)。

**Interfaces:**
- Consumes: `POST /api/v1/libraries/{id}/items/{item_id}/markers/detect` 的 `theintrodb_only` 模式，随后调用 `POST .../chapters/refresh?file_id={file_id}`。电影使用 `UnitKey::WHOLE`。
- Produces: 保持 HTTP 形状与 `clear_for_refresh(state: &ApiState, row: &FileCoverage, unit: UnitKey, media: &Media) -> Result<(), ChapterRefreshError>`，让 `unit_marker_on` 读取的当前版本云端标记继续参与 `project_chapters`。

**实测结果**

时长 7200 秒的电影通过回环桩显式同步，返回 `updated_episodes=1`，来源为 `theintrodb`，片头 0–90 秒，片尾 6900–7180 秒。随后让章节探测返回空列表，使用 `recapture` 刷新同一文件。HTTP 返回 200，`chapters=[]`，`fingerprint_refresh_queued=false`，`get_file_marker` 由存在变为 `None`。

[`crates/api/src/marker_resolver.rs:165`](../../../crates/api/src/marker_resolver.rs#L165) 清除所有未锁定的正式标记。[`crates/api/src/theintrodb_lookup.rs:374`](../../../crates/api/src/theintrodb_lookup.rs#L374) 写入的云端标记未锁定。自动查询只对 TV 单集开放，电影没有恢复该记录的后续步骤。回环桩仅模拟云端服务，未访问真实 TheIntroDB。

- [ ] **1. 验证失败。** 确认检测先成功，失败点为刷新后同一文件的 `StoredFileMarker` 丢失。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- review_0da_refresh_movie_after_theintrodb --test-threads=4
```

- [ ] **2. 增加空结果和读取失败的对照。** 在同模块新增 `review_0da_movie_refresh_sources`，用独立夹具覆盖 `reuse_valid` 与 `recapture`、本地 `Some(vec![])` 与 `None`。另用真实本地 STRM 文件登记来源并配合 `PanicChapterProbe`。断言正式标记的文件版本、来源、范围、更新时间均未改变。对成功响应，检查返回章节和 `GET .../chapters?file_id=...&stored_only=true` 均覆盖原片头和片尾。
- [ ] **3. 增加保护边界。** 新增 `review_0da_movie_refresh_ownership`。分别覆盖人工锁定、旧版本被替换、仅有 `chapter` 来源且新实体章节时间已变。预期锁定值原样保留，旧版本不显示，纯实体章节结果可更新。通过公开接口显式更新云端结果，确认未把云端标记永久锁定。
- [ ] **4. 限定清除范围。** 将 `clear_for_refresh` 的 `_media` 改为 `media`。在已有 Library 写入上下文内，继续清除实体章节缓存，通过 `unit_marker_on` 读取当前记录。沿用原有错误映射。只有存在且不受保护的标记才执行原删除分支。保留条件如下。

```rust
let keep = current.as_ref().is_some_and(|m| {
    m.locked || (media.kind == domain::MediaKind::Movie
        && unit == UnitKey::WHOLE
        && m.source == "theintrodb")
});
```

- [ ] **5. 验证发布顺序。** 在 `resolve_without_store` 中保留物理章节读取，通过 [`crates/api/src/marker_resolver.rs:347`](../../../crates/api/src/marker_resolver.rs#L347) 叠加最新正式标记。不得向实体章节缓存写入合成项。测试在探测期间人工锁定，刷新完成后读到最新锁定值。当前修复采用显式云端同步结果优先的策略，新增自动电影查询和修改 TV 查询范围均不在本次范围内。
- [ ] **6. 运行对照。** 确认新增测试、既有电影同步、TV 锁定和选集任务全部通过，并检查 `git diff --stat` 只出现本任务相关改动。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- review_0da_refresh_movie review_0da_movie_refresh marker_standalone_control::review_fixes:: episode_admission:: --test-threads=4
```

- [ ] **7. 实施提交单元。** 全部验收通过后，将 `marker_resolver.rs` 与对应测试作为一个提交，建议标题 `fix(api): preserve synced movie markers during chapter refresh`。

## 实施后的验收

- [ ] 确认本方案所有新增测试和对照测试均通过，核对过滤器实际命中测试数。运行格式、静态检查和差异检查。

```sh
python3 scripts/with-build-lock.py cargo fmt --all -- --check
python3 scripts/with-build-lock.py cargo clippy -j4 --all-targets -- -D warnings
git diff --check
git diff --cached --check
```

- [ ] 所有待实施方案完成后，在允许回环监听的环境中独占执行一次全量回归。多份方案一起实施时共用这一次结果。以下命令属于未来验收，本次审查未运行全量。

```sh
python3 scripts/with-build-lock.py --exclusive cargo test -j8 --workspace --no-fail-fast -- --test-threads=8
```

- [ ] 仅在实施获准且全部通过后，在当前分支按任务提交对应源码与测试，排除本地开发文档。不推送。

## 附录 · 已在目标提交的独立副本中运行的测试补丁

<details>
<summary>展开查看测试差异</summary>

```diff
diff --git a/crates/api/tests/marker_standalone_control/review_fixes.rs b/crates/api/tests/marker_standalone_control/review_fixes.rs
--- a/crates/api/tests/marker_standalone_control/review_fixes.rs
+++ b/crates/api/tests/marker_standalone_control/review_fixes.rs
@@ -740,3 +740,51 @@
     assert_eq!(diag["job"]["status"], "succeeded");
     state.probe.shutdown_workers().await.unwrap();
 }
+
+#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
+async fn review_0da_refresh_movie_after_theintrodb() {
+    struct NoChapters;
+    impl api::marker_resolver::ChapterProbe for NoChapters {
+        fn probe(&self, _: &Path) -> Option<Vec<marker::Chapter>> {
+            Some(vec![])
+        }
+    }
+    let dir = tempfile::tempdir().unwrap();
+    let server = StubIntroDbServer::start();
+    let state = test_state(dir.path(), ControllableFingerprint::fast())
+        .with_chapter_probe(Arc::new(NoChapters))
+        .with_theintrodb_factory(Arc::new(StubIntroDbFactory(server.url.clone())));
+    state
+        .store()
+        .save_raw_scrape_settings(r#"{"theintrodb_enabled":true}"#)
+        .unwrap();
+    let app = api::router(state.clone());
+    let (lib, media, fid) = seed_movie_with_duration(&state.store(), dir.path(), 7_200_000);
+    let base = format!("/api/v1/libraries/{lib}/items/{media}");
+    let post = |suffix: &str, body: Value| {
+        app.clone().oneshot(common::request(
+            "POST",
+            &format!("{base}/{suffix}"),
+            Some("management-secret"),
+            body,
+        ))
+    };
+    let detected = post("markers/detect", json!({"mode":"theintrodb_only"}))
+        .await
+        .unwrap();
+    assert_eq!(detected.status(), StatusCode::OK);
+    assert_eq!(common::json_data(detected).await["updated_episodes"], 1);
+    let read = || state.store().get_file_marker(fid, UnitKey::WHOLE).unwrap();
+    let before = read().unwrap();
+    assert_eq!(before.source, "theintrodb");
+    let response = post(
+        &format!("chapters/refresh?file_id={fid}"),
+        json!({"capture_policy":"recapture"}),
+    )
+    .await
+    .unwrap();
+    assert_eq!(response.status(), StatusCode::OK);
+    let chapters = common::json_data(response).await;
+    assert!(chapters["chapters"].is_array(), "{chapters}");
+    assert_eq!(read(), Some(before), "{chapters}");
+}
```

</details>
