# STRM 转换后旧会话的 Web 和 Jellyfin 取流 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 活跃会话继续播放原本地文件时，确保响应来自已经核验的文件。同名新文件的内容不得进入旧会话。

**Architecture:** 让来源校验返回已打开的文件并转移其所有权。Web 直接使用该文件，Jellyfin 通过 `ResolvedVideoStream` 把同一个句柄传给路由。原有会话、可见性、设备和来源检查保持生效。

**Tech Stack:** Rust 2024、Axum、Tokio、Tower、SQLite，使用真实路由及临时本地媒体文件。

**Spec:** [`docs/adr/0005-jellyfin-compatible-playback.md`](../../../docs/adr/0005-jellyfin-compatible-playback.md)、[`docs/plugins/process-plugins.md:523`](../../../docs/plugins/process-plugins.md#L523)、[`crates/api/tests/jellyfin/event_sources.rs:671`](../../../crates/api/tests/jellyfin/event_sources.rs#L671)。

## Global Constraints

- 审查范围为 `origin/main@92eab65f` 到 `feat/marker-detection@0dae97c1`。本文仅供后续实施，开发文档留在本地。项目未上线，直接修改目标设计，不引入升级、迁移或兼容逻辑。
- SQLite 是唯一事实来源。每库单写者，读取走对应读池。写前复查准入，事务内只执行必要数据库操作。不得嵌套 writer 或持锁跨 `.await`、文件或网络 IO。跨库操作必须可重放。
- 保持媒体信息 worker 和远程读取并发默认各 1、可调 1–8。远程读取间隔默认 500 ms、可调 0–60000 ms。插件不使用密钥，保留包与资产 SHA-256、管理员鉴权、按包授权、权限检查及宿主管理的 Site 凭据隔离。
- 生产 Rust 文件最多 800 行，函数最多 120 行，测试文件最多 3000 行。先写公开行为测试，避免断言 SQL 文本、内部调用次数和固定时序。只用本地夹具，测试环境允许回环监听和子进程，普通构建最多两组同时运行。临时文件放在 `/tmp`，用后删除。

## Review Focus

1. 原片在校验前被同名文件替换时，旧请求返回 404。
2. 原片在校验后被原子替换时，Web 和 Jellyfin 的 Range 都只能读到原文件或明确拒绝请求。
3. 响应头生成后再移动文件，响应体、长度和范围仍对应同一文件。
4. 已停止的会话、已撤销的设备和错误的媒体来源无法借用旧文件。
5. 正常 GET、HEAD、非法 Range 和新会话 STRM 跳转保持既有状态码与播放事件语义。

---

## 复现准备

附录在 [`crates/api/tests/jellyfin/event_sources.rs`](../../../crates/api/tests/jellyfin/event_sources.rs) 加入两个路由测试。复用真实 Jellyfin 登录和播放会话，用同一用户、设备和会话分别向 Web 与 Jellyfin 发起 Range 请求。审查时在临时副本复用目标提交的 Cargo 产物，用 `rustc --test` 编译测试模块，两轮得到相同替换内容。未依赖外部播放器或网盘。

- [ ] 在仓库根目录核对并应用一次测试补丁。已应用时跳过。

```sh
plan="docs/superpowers/plans/2026-12-27-marker-detection-review-0dae97c1-playback.md"
extract_playback_review_tests() {
    sed -n '/^```diff$/,/^```$/p' "$plan" | sed '1d;$d'
}
extract_playback_review_tests | git apply --check --whitespace=error - &&
    extract_playback_review_tests | git apply --whitespace=error -
```

### Task 1 · P1 两个接口在版本校验后重新按路径打开文件，旧会话读到新文件

**Files:**
- Modify: [`crates/api/src/media_server_provider/stream_binding.rs:141`](../../../crates/api/src/media_server_provider/stream_binding.rs#L141) 与 [`crates/api/src/media_server_provider.rs:33`](../../../crates/api/src/media_server_provider.rs#L33)，提供共享的旧文件打开与校验入口。
- Modify: [`crates/api/src/http/playback/session.rs:442`](../../../crates/api/src/http/playback/session.rs#L442)、[`crates/api/src/http/playback/session.rs:549`](../../../crates/api/src/http/playback/session.rs#L549)，让 Web 使用校验过的文件。
- Modify: [`crates/api/src/media_server_provider/sync_operations.rs:224`](../../../crates/api/src/media_server_provider/sync_operations.rs#L224)、[`crates/api/src/media_server_provider.rs:690`](../../../crates/api/src/media_server_provider.rs#L690) 和 [`crates/api/src/media_server_provider/playback.rs:256`](../../../crates/api/src/media_server_provider/playback.rs#L256)，沿现有的播放准备流程传递句柄。
- Modify: [`crates/media-server/src/provider/mod.rs:325`](../../../crates/media-server/src/provider/mod.rs#L325)、[`crates/media-server/src/provider/mod.rs:620`](../../../crates/media-server/src/provider/mod.rs#L620) 与 [`crates/media-server/src/routes/media/playback.rs:325`](../../../crates/media-server/src/routes/media/playback.rs#L325)、[`crates/media-server/src/routes/media/playback.rs:382`](../../../crates/media-server/src/routes/media/playback.rs#L382)，更新协议对象及路由。
- Test: [`crates/api/tests/jellyfin/event_sources.rs:671`](../../../crates/api/tests/jellyfin/event_sources.rs#L671)、[`crates/media-server/tests/playback_stream.rs:400`](../../../crates/media-server/tests/playback_stream.rs#L400)。Web 正常会话对照见 [`crates/api/tests/playback_read_regression/activity_and_stream.rs:245`](../../../crates/api/tests/playback_read_regression/activity_and_stream.rs#L245)。

**Interfaces:**
- Consumes: `active_strm_local_source` 解析出的原路径、绑定版本和 `library::observe_open_source`。继续调用 `stream_matches_binding` 并按原逻辑核对可见性、Media、设备、会话状态和文件版本。
- Produces: `open_verified_local_file(path: &std::path::Path, expected_version: &str) -> Option<std::fs::File>`。在 `stream_binding.rs` 定义 `pub(super) struct BoundStreamSource`，字段为 `file: domain::LibraryFile`、`is_strm: bool` 和 `verified_local: Option<std::fs::File>`，字段可见性同结构体。`resolve_stream_source_bound_sync` 返回 `Result<Option<BoundStreamSource>, String>`。协议层 `ResolvedVideoStream` 新增 `pub verified_local: Option<std::fs::File>`，其余字段和 HTTP 协议保持不变。

**实测结果**

原文件为 16 字节，`bytes=0-3` 首次返回 `0123`。确认播放已进入 Active，执行转换并断言 `deferred_local_deletion=true`。保留原文件硬链接，用另一个同长度文件在请求的不同挂起点替换原路径。两轮中 Web 与 Jellyfin 全部返回过 `206` 和 `ZZZZ`。这证明实际响应包含替换文件的数据。测试以响应状态和字节为判据，遍历不同的异步恢复时机，不固定某一次调度。

Web 的校验函数只返回成功或失败，Jellyfin 的同步解析也仅保留路径。两处服务响应时都会再次打开路径。即使最初的版本、设备和 inode 校验全部成功，第二次打开的文件仍可能变化。

- [ ] **1. 运行重现。** 两项都应在 HTTP 响应断言失败，转换前的正常请求须先得到 `0123`。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test jellyfin -- review_0da_web_range_swap review_0da_jellyfin_range_swap --test-threads=4
```

- [ ] **2. 补文件生命周期测试。** 在同模块新增 `review_0da_stream_body_after_move`，取到响应头后再替换原路径，验证 200 全量与 206 部分读取的长度、范围及原文件内容。再在调用路由前替换，验证旧会话得到 404。加入停止会话、撤销设备和错误来源的拒绝对照，确保无新文件字节。只在夹具中创建和移动文件。
- [ ] **3. 返回已验证文件。** 在 `stream_binding.rs` 替换 `verify_local_file_version`，保留普通文件、符号链接、Unix 设备和 inode 校验，使用当前打开文件的元数据与 `observe_open_source`，一致时返回该句柄。IO 或身份校验失败返回 `None`，保留脱敏日志。删除旧的布尔重导出，改为 `pub(crate) use stream_binding::open_verified_local_file;`。此路径处理的是本地原片。
- [ ] **4. 接通 Web。** 把 `verify_strm_local_version` 改成返回 `Result<tokio::fs::File, StatusCode>` 的异步打开函数。沿用 `spawn_blocking`，校验失败时拒绝请求，成功时 `tokio::fs::File::from_std` 接管句柄。`session_stream` 在 `expected_local_version` 存在时只走该函数，其他本地文件沿用现有打开路径。大小、Range 和完整响应体统一从同一文件读取。重跑第 1 步中的 Web 用例，应通过。
- [ ] **5. 接通 Jellyfin。** 普通来源构造 `BoundStreamSource` 时令 `verified_local=None`。旧会话解析分支必须取得 `Some(file)`，失败时立即返回 `Ok(None)`，后续绑定检查失败直接释放句柄。在 `prepare_video_stream` 将结构体整体传给 `playback::resolved_video_stream`，拆出句柄放入协议对象，回调只捕获原有元数据。`media_server_provider.rs` 已有 798 行，保持此处为委托，构造细节留在子模块。默认 trait 构造保留普通来源行为，设置 `verified_local: None`。
- [ ] **6. 在路由消费句柄。** 保留原有 STRM 302 分支。对本地响应使用下列分支，随后只调用一次 `stream_file`。`None` 只能由普通来源提供，不允许在已验证文件读取失败后再按路径重试。

```rust
let file = match verified_local {
    Some(file) => File::from_std(file),
    None => File::open(&path).await.map_err(|_| StatusCode::NOT_FOUND)?,
};
let response = stream_file(file, &path, headers).await?;
```

- [ ] **7. 覆盖协议边界。** 在 `playback_stream.rs` 的测试 provider 增加准备完成后原路径已变化的场景，校验 `Range: bytes=1-3` 仍来自传入句柄。对照 GET、HEAD、416 及 STRM 302。只有成功 GET 触发原有的播放通知，HEAD 与失败请求不产生该副作用。用已停止、已撤销和错误来源测试检查绑定限制。
- [ ] **8. 回归。** 第 1 步与以下测试全部通过。旧会话在文件完整时继续读原片，换片后只允许拒绝或读已打开的旧文件，新会话继续按 STRM 跳转。此修复针对路径替换，不承诺在同一 inode 上进行并发覆写时产生不可变快照。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test jellyfin --test playback_read_regression -- event_sources:: activity_and_stream:: --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 --locked -p media-server --test playback_stream -- --test-threads=4
```

- [ ] **9. 实施提交单元。** 两个 crate 的协议类型、构造、消费与对应回归放在同一可编译提交中，建议标题 `fix(playback): stream active STRM sessions from the verified local file`。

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
diff --git a/crates/api/tests/jellyfin/event_sources.rs b/crates/api/tests/jellyfin/event_sources.rs
--- a/crates/api/tests/jellyfin/event_sources.rs
+++ b/crates/api/tests/jellyfin/event_sources.rs
@@ -1245,3 +1245,128 @@
         StatusCode::NOT_FOUND
     );
 }
+
+#[tokio::test]
+async fn review_0da_jellyfin_range_swap() {
+    check_range_swap(false).await;
+}
+#[tokio::test]
+async fn review_0da_web_range_swap() {
+    check_range_swap(true).await;
+}
+
+async fn check_range_swap(web: bool) {
+    let f = Fixture::new();
+    let info = f.info("").await;
+    let source = info["MediaSources"][0]["Id"].as_str().unwrap();
+    let sid = info["PlaySessionId"].as_str().unwrap();
+    f.event("", "/Sessions/Playing", Some(source), Some(sid), 10_000_000)
+        .await;
+    assert_eq!(f.state().0.unwrap().position_ms, 1_000);
+    let url = if web {
+        format!("/api/v1/playback/sessions/{sid}/stream?device_id={DEVICE}")
+    } else {
+        format!(
+            "/Videos/{}/stream?MediaSourceId={source}&PlaySessionId={sid}",
+            f.item
+        )
+    };
+    let range = || {
+        f.app.clone().oneshot(
+            Request::get(url.clone())
+                .header("authorization", "Bearer admin-token")
+                .header("X-Emby-Device-Id", DEVICE)
+                .header("range", "bytes=0-3")
+                .body(Body::empty())
+                .unwrap(),
+        )
+    };
+    let before = range().await.unwrap();
+    assert_eq!(before.status(), StatusCode::PARTIAL_CONTENT);
+    assert_eq!(
+        to_bytes(before.into_body(), 1024).await.unwrap().as_ref(),
+        b"0123"
+    );
+    let path = f._tmp.path().join("matrix.mkv");
+    let entry = f
+        .store
+        .file_coverage_by_path(&path.display().to_string())
+        .unwrap()
+        .unwrap();
+    let state = ApiState::new(
+        Store::open(f._tmp.path().join("data")).unwrap(),
+        "admin-token".into(),
+        RegistrySnapshot::builtin().unwrap(),
+        Arc::new(NoFetch),
+        Arc::new(MemoryDownloader::new(f._tmp.path().join("stage"))),
+    )
+    .unwrap();
+    let outcome = api::strm_transition::replace_with_strm(
+        &state,
+        api::strm_transition::ReplaceWithStrmRequest {
+            library_id: entry.file.library_id,
+            root_id: Some(
+                f.store
+                    .list_library_roots()
+                    .unwrap()
+                    .into_iter()
+                    .find(|root| root.path == f._tmp.path())
+                    .unwrap()
+                    .id,
+            ),
+            relative_path: "matrix.mkv".into(),
+            expected_file_id: entry.file.file_id,
+            expected_version: entry.file.version.clone(),
+            strm_url: "https://example.invalid/play/review".into(),
+            delete_local: true,
+            expected_size_bytes: Some(16),
+        },
+    )
+    .await
+    .unwrap();
+    assert!(matches!(
+        outcome,
+        api::strm_transition::ReplaceWithStrmOutcome::Applied {
+            deferred_local_deletion: true,
+            ..
+        }
+    ));
+    assert!(path.exists());
+    let backup = path.with_extension("keep");
+    let other = path.with_extension("new");
+    for step in 0..32 {
+        std::fs::hard_link(&path, &backup).unwrap();
+        std::fs::write(&other, b"ZZZZZZZZZZZZZZZZ").unwrap();
+        let mut request = std::pin::pin!(range());
+        let mut turn = 0;
+        let mut swapped = false;
+        let response = std::future::poll_fn(|cx| {
+            if turn == step {
+                std::fs::rename(&other, &path).unwrap();
+                swapped = true;
+            }
+            turn += 1;
+            request.as_mut().poll(cx)
+        })
+        .await
+        .unwrap();
+        let status = response.status();
+        let bytes = to_bytes(response.into_body(), 65536).await.unwrap();
+        if swapped {
+            std::fs::rename(&backup, &path).unwrap();
+        } else {
+            std::fs::remove_file(&backup).unwrap();
+            std::fs::remove_file(&other).unwrap();
+        }
+        assert!(
+            status == StatusCode::NOT_FOUND
+                || (status == StatusCode::PARTIAL_CONTENT && bytes.as_ref() == b"0123"),
+            "step={step}, status={status}, bytes={bytes:?}"
+        );
+        if !swapped {
+            assert_eq!(status, StatusCode::PARTIAL_CONTENT);
+            return;
+        }
+    }
+    panic!("no unswapped control request");
+}
```

</details>
