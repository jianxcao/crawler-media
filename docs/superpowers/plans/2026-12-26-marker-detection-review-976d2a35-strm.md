# STRM 转换与 Jellyfin 续播 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 阻止不可读的 STRM 替换原片，让转换前已在播放的设备继续读取原文件。

**Architecture:** 写入前用播放端解析器验证实际落盘内容。续播只允许复用当前用户与设备已有的精确活动绑定，并保留文件身份校验。

**Tech Stack:** Rust 2024、Tokio、Axum、SQLite、Cargo 集成测试。

**Spec:** [0005-jellyfin-compatible-playback.md](../../../docs/adr/0005-jellyfin-compatible-playback.md)、[process-plugins.md:416](../../../docs/plugins/process-plugins.md#L416)。

## Global Constraints

- 审查范围为 `origin/main@92eab65f...feat/marker-detection@976d2a35`。以下为待实施方案。项目未上线，直接调整初始结构和全部调用方，无旧版本兼容、数据迁移或过渡接口。
- 读走对应的只读池，写使用单库唯一 writer。事务内复核版本、租约与准入。不得嵌套 writer，不持锁跨异步等待、网络或文件 IO，不依赖跨库原子提交。
- 插件不使用密钥。保留包及资产 SHA-256、管理员鉴权、按包授权、权限和宿主管理的 Site 凭据隔离。
- 媒体信息 worker 和远程读取并发默认各 1，范围 1–8。间隔默认 500 ms，范围 0–60000 ms。生产 Rust 文件最多 800 行，函数最多 120 行，测试文件最多 3000 行。
- 下文的代码片段说明关键判定或接口。末尾附录为完整测试补丁，使用独立副本与目标提交的 Cargo 产物通过 `rustc --test` 验证。命令在仓库根目录运行，普通测试最多同时执行两组，允许本机进程和回环监听，使用本地夹具。

## 复现准备

- [ ] 执行一次下列命令，提取并加入此方案的 2 个回归用例。若已加入则跳过。实现前只运行对应测试，先确认失败与描述一致。

```sh
plan="docs/superpowers/plans/2026-12-26-marker-detection-review-976d2a35-strm.md"
extract_review_tests() {
    sed -n '/^```diff$/,/^```$/p' "$plan" | sed '1d;$d'
}
extract_review_tests | git apply --check --whitespace=error - &&
    extract_review_tests | git apply --whitespace=error -
```

### Task 1 · P1 · 拒绝播放端无法解析的地址

**Files:** [strm_transition.rs:59](../../../crates/api/src/strm_transition.rs#L59)、[strm_transition.rs:204](../../../crates/api/src/strm_transition.rs#L204)、[staged_file.rs:44](../../../crates/api/src/strm_transition/staged_file.rs#L44)、[target.rs:277](../../../crates/marker/src/target.rs#L277)。测试见 [strm_transition.rs](../../../crates/api/tests/strm_transition.rs)。

**Interfaces:** 保留 `validate_strm_url(raw: &str) -> Result<(), ReplaceWithStrmError>`，复用 `marker::target::parse_strm_url(buf: &[u8]) -> Option<String>`。入参错误沿用 `Invalid`。

**实测**　在没有活动会话时，传入 `https:/nas.example/movie` 和 `delete_local=true`。URL 库容错解析后通过 scheme 校验，暂存函数按原字节写盘。操作返回 `Applied`，原片消失，生成的文件由 `marker::read_strm_url` 读取时得到 `None`。没有访问外网。

- [ ] 从附录加入 `review_976_unreadable_strm`，先执行下方命令。预期命中 1 项，在上述行为断言失败。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- review_976_unreadable_strm --test-threads=4
```

- [ ] 保留长度上限 8192 字节和控制字符检查。在首次查库与创建临时文件之前，要求原始输入具有完整的 HTTP(S) 前缀，并通过实际播放解析器。继续校验 URL 的主机和语法，拒绝缺失斜杠的格式。避免重新编码插件的查询参数。

```rust
let playable = marker::target::parse_strm_url(raw.as_bytes())
    .ok_or_else(|| ReplaceWithStrmError::Invalid("unreadable STRM URL".into()))?;
let parsed = url::Url::parse(&playable)
    .map_err(|_| ReplaceWithStrmError::Invalid("invalid STRM URL".into()))?;
if parsed.host_str().is_none() || raw.trim() != raw {
    return Err(ReplaceWithStrmError::Invalid("invalid STRM target".into()));
}
```

- [ ] 在原测试中追加对照。无斜杠、单斜杠、控制字符和超长地址均拒绝，原字节、FileVersion、硬链和待删除队列保持原样。合法大小写混合 scheme、百分号编码和重复参数须原样写盘且读回等价。`delete_local=false` 同样先校验。
- [ ] 复查 `check_duplicate_strm`。仅相同来源版本且播放端可读、URL 等价时返回 Duplicate。日志只记录文件 ID 和错误类型，避免打印完整播放地址。
- [ ] 复跑本节命令并确认 1 项通过，按下方验收命令跑对照。单独检查本任务的实现与测试差异。

### Task 2 · P1 · 转换期间保留隐式会话的 Range 取流

**Files:** [sync_operations.rs:195](../../../crates/api/src/media_server_provider/sync_operations.rs#L195)、[sync_operations.rs:222](../../../crates/api/src/media_server_provider/sync_operations.rs#L222)、[playback.rs:77](../../../crates/api/src/media_server_provider/playback.rs#L77)、[playback.rs:114](../../../crates/api/src/media_server_provider/playback.rs#L114)。测试见 [event_sources.rs](../../../crates/api/tests/jellyfin/event_sources.rs)。

**Interfaces:** 将 `lookup_active_session_id(provider: &ApiServerProvider, user_id: UserId, device_id: &str) -> Result<Option<String>, String>` 的可见性限于父模块。复用 `resolve_active_strm_local_entry` 和 `stream_matches_binding`，不新增路由。

**实测**　同一设备只携带旧 MediaSourceId，省略 PlaySessionId。转换前请求 `bytes=0-3` 得 206 与 `0123`，转换后原文件仍在，同一请求得 404。进度 3 秒、停止 5 秒和历史 1 条均正确。事件处理已支持隐式会话，取流路径仍在缺少显式 ID 时提前返回。

- [ ] 从附录加入 `review_976_implicit_range`，先执行下方命令。预期命中 1 项，在上述行为断言失败。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test jellyfin -- review_976_implicit_range --test-threads=4
```

- [ ] 保留正常来源解析优先。只有解析失败、明确给出原物理来源、设备存在且没有显式会话 ID 时，才按用户和设备查活动会话。若显式 ID 无效，直接拒绝。保留设备撤销、当前 Library 可见性及用户隔离检查。

```rust
let implicit = if entry.is_none() && play_session_id.is_none() && explicit_source.is_some() {
    let Some(device) = device_id else { return Ok(None) };
    playback::lookup_active_session_id(self, user_id, device)?
} else {
    None
};
let effective_session = play_session_id.or(implicit.as_deref());
```

- [ ] 让缺失条目的恢复分支和后面的 `stream_matches_binding` 都使用 `effective_session`。保留 `preferred_source` 检查和锁外 `verify_local_file_version`，不得按文件名查找，也不能创建会话或延长已停止的会话。
- [ ] 补测另一用户、同用户另设备、错误显式 ID、已停止、过期、原片被替换和不匹配的 MediaSourceId，均不得返回旧字节。无显式来源且无会话的新请求应走当前 STRM。保留原有显式会话的 206 和进度、历史断言。
- [ ] 复跑本节命令并确认 1 项通过，按下方验收命令跑对照。单独检查本任务的实现与测试差异。

## 验收

- [ ] 运行以下回归。新旧用例均须通过，确认过滤条件命中对应模块。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 --test jellyfin -- strm_transition:: event_sources:: --test-threads=4
```

- [ ] 所有方案实施完成后执行以下检查。全量套件统一跑一次。通过后按任务分别提交实现和测试，开发文档保留本地，不提交、不推送。

```sh
python3 scripts/with-build-lock.py cargo fmt --all -- --check
python3 scripts/with-build-lock.py cargo clippy -j4 --all-targets -- -D warnings
python3 scripts/with-build-lock.py --exclusive cargo test -j8 --workspace --no-fail-fast -- --test-threads=8
git diff --check
git diff --cached --check
```

## 附录 · 复现测试

<details>
<summary>展开仅含测试的补丁</summary>

```diff
diff --git a/crates/api/tests/strm_transition.rs b/crates/api/tests/strm_transition.rs
--- a/crates/api/tests/strm_transition.rs
+++ b/crates/api/tests/strm_transition.rs
@@ -952,3 +952,25 @@
         "{result:?}"
     );
 }
+
+#[tokio::test]
+async fn review_976_unreadable_strm() {
+    let fix = PresenceFixture::new();
+    let rel = "Invalid/Invalid.mkv";
+    let (lib, _, path, _, size) = seed_local_movie(&fix, rel, false);
+    let before = std::fs::read(&path).unwrap();
+    let raw = "https:/nas.example/movie";
+    let req = current_req(&fix, lib, rel, raw.into(), true, Some(size));
+    let result = replace_with_strm(&fix.state, req).await;
+    let target = path.with_extension("strm");
+    let parsed = marker::read_strm_url(&target);
+    assert_eq!(
+        (
+            matches!(result, Err(ReplaceWithStrmError::Invalid(_))),
+            std::fs::read(&path).ok() == Some(before),
+            target.exists(),
+        ),
+        (true, true, false),
+        "{result:?}, playable={parsed:?}"
+    );
+}
diff --git a/crates/api/tests/jellyfin/event_sources.rs b/crates/api/tests/jellyfin/event_sources.rs
--- a/crates/api/tests/jellyfin/event_sources.rs
+++ b/crates/api/tests/jellyfin/event_sources.rs
@@ -1021,3 +1021,106 @@
         .await;
     assert_eq!(f.state().0.unwrap().position_ms, 1_000);
 }
+
+#[tokio::test]
+async fn review_976_implicit_range() {
+    let f = Fixture::new();
+    let info = f.info("").await;
+    let source = info["MediaSources"][0]["Id"].as_str().unwrap();
+    f.event("", "/Sessions/Playing", Some(source), None, 10_000_000)
+        .await;
+    assert_eq!(f.state().0.unwrap().position_ms, 1_000);
+    let range = || {
+        f.app.clone().oneshot(
+            Request::get(format!("/Videos/{}/stream?MediaSourceId={source}", f.item))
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
+    let after = range().await.unwrap();
+    let status = after.status();
+    let bytes = to_bytes(after.into_body(), 65536).await.unwrap();
+    f.event(
+        "",
+        "/Sessions/Playing/Progress",
+        Some(source),
+        None,
+        30_000_000,
+    )
+    .await;
+    let progress = f.state().1.unwrap().position_ms;
+    f.event(
+        "",
+        "/Sessions/Playing/Stopped",
+        Some(source),
+        None,
+        50_000_000,
+    )
+    .await;
+    let (active, unit, logs) = f.state();
+    assert_eq!(
+        (
+            status,
+            progress,
+            active.is_none(),
+            unit.unwrap().position_ms,
+            logs.len()
+        ),
+        (StatusCode::PARTIAL_CONTENT, 3_000, true, 5_000, 1)
+    );
+    assert_eq!(bytes.as_ref(), b"0123");
+}
```

</details>
