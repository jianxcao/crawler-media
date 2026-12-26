# STRM 发布与原片删除 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 确保已替换或损坏的 STRM 不会触发错误发布或原片删除。

**Architecture:** 把转换的目标版本保存到删除意图，清理时同时验证账本、文件身份和内容。写入排队期间引入持久化的转换记录，未确认的目标不能产生清理副作用。

**Tech Stack:** Rust 2024、Tokio、SQLite、Cargo 集成测试。

**Spec:** [`docs/plugins/process-plugins.md:416`](../../../docs/plugins/process-plugins.md#L416)、[`docs/plugins/process-plugins.md:501`](../../../docs/plugins/process-plugins.md#L501)、[`docs/adr/0005-jellyfin-compatible-playback.md`](../../../docs/adr/0005-jellyfin-compatible-playback.md)。

## Global Constraints

- 基线 `origin/main@92eab65f`，目标 `feat/marker-detection@5ea1e7d1`。以下为待实施方案。项目尚未上线，直接修改初始定义和所有调用点，不做升级迁移或兼容层。
- 读走对应读池。每库唯一 writer，写事务内复核准入和版本，禁止嵌套 writer、跨库原子性假设及持锁跨异步等待、网络或文件 IO。
- 插件不使用密钥。保留包和资产 SHA-256、管理员鉴权、按包授权、权限检查和 Site 凭据隔离。
- 媒体信息 worker 和远程读并发默认各 1，可调 1–8。间隔默认 500 ms，可调 0–60000 ms。生产 Rust 文件最多 800 行，函数最多 120 行，测试文件最多 3000 行。
- 使用本机夹具。普通测试最多同时执行两组，须支持本机进程和回环监听。下列测试仅在独立副本中运行，未更改仓库测试文件。

## Review Focus

1. 播放期间目标被等长覆盖并保留时间戳，原片必须保留。
2. 目标仍为合法 URL 但改指另一部影片，也不能删除原片。
3. 等待 Library writer 期间目标被替换，旧版本不得发布成功。
4. 写入超时或请求取消时，不能回滚其他程序写入的文件。
5. 重启后只允许清理已完成确认且仍匹配的转换，活动播放继续推迟删除。

---

## 复现准备

- [ ] 在仓库根目录提取附录测试并加入 [`crates/api/tests/strm_transition.rs`](../../../crates/api/tests/strm_transition.rs)。只执行一次。审查时以当前提交的 Cargo 产物编译独立 `rustc --test` 入口，两轮都在下文的行为断言失败。实施时使用已登记的 Cargo 入口。

```sh
plan="docs/superpowers/plans/2026-12-26-marker-detection-review-5ea1e7d1-strm.md"
extract_review_tests() {
    sed -n '/^```diff$/,/^```$/p' "$plan" | sed '1d;$d'
}
extract_review_tests | git apply --check --whitespace=error - &&
    extract_review_tests | git apply --whitespace=error -
```

### Task 1 · P1 · 延迟删除没有核对 STRM 内容

**Files:** [`crates/api/src/http/file_delete.rs:37`](../../../crates/api/src/http/file_delete.rs#L37)、[`crates/api/src/http/file_delete.rs:137`](../../../crates/api/src/http/file_delete.rs#L137)、[`crates/api/src/strm_transition.rs:238`](../../../crates/api/src/strm_transition.rs#L238)、[`crates/store/src/pending_file_deletions.rs:68`](../../../crates/store/src/pending_file_deletions.rs#L68)、[`crates/store/src/pending_file_deletions/connection.rs:4`](../../../crates/store/src/pending_file_deletions/connection.rs#L4)、[`crates/store/src/library_write/strm_transition.rs:241`](../../../crates/store/src/library_write/strm_transition.rs#L241)、[`crates/store/src/schema/v1/library.sql:511`](../../../crates/store/src/schema/v1/library.sql#L511)、[`crates/library/src/source_observation.rs:82`](../../../crates/library/src/source_observation.rs#L82)。测试见 [`crates/api/tests/strm_transition.rs`](../../../crates/api/tests/strm_transition.rs)。

**Interfaces:** 保留 `check_required_target` 的三类结果语义。在 `RequiredDeletionTarget` 中为 STRM 保存 `expected_version: Option<domain::FileVersion>`。通用伴随文件不要求 STRM 版本，STRM 删除意图必须有版本。

**实测**　建立本地播放会话后执行转换，确认删除已推迟。停止播放，在清理前原地写入等长无效内容并恢复原 mtime。播放解析已返回 None，但触发清理后原 mkv 消失。目标检查只比对路径、设备、inode、长度和时间。

- [ ] 确认附录中的 `review_5ea_damaged_strm` 已加入上述测试模块。执行下列命令，预期命中 1 个测试，并在上文所述断言失败。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- review_5ea_damaged_strm --test-threads=4
```

- [ ] 给初始删除表增加目标 revision、source_version 两列和成对约束，同步所有插入、查询和解码。用 `transition_file_to_strm` 已计算的 new_revision 和 new_source_version 生成删除条件，不接受请求方自报的转换后版本。
- [ ] 在 `queued_path_was_reused` 中要求当前 File ID、路径、发布状态及目标 FileVersion 均一致。锁外打开目标，用同一文件句柄取得身份和有界内容。复用 `marker::target::parse_strm_url` 及现有 STRM 规范化版本计算，不能将不可解析内容的兜底摘要视为有效播放地址。
- [ ] 读取前后比对文件身份，并复核路径仍指向该文件。目标缺失、内容不符或版本变化时保留原片并废弃过期删除意图。暂时读错误保留重试，禁止先删除后检查。即时与重启清理复用同一判断，避免在日志中输出完整 URL。
- [ ] 覆盖审查重点 1、2、5。新增合法等长异目标、重开 Store 后目标损坏、目标不变且会话结束三组用例。断言前两组保留原片，正常组最终删除。保留伴随文件、硬链和活动会话的现有测试。
- [ ] 复跑本节测试，确认命中 1 项并通过。再跑下方对照，单独核查本任务的实现和测试差异。按任务暂存，避免把下一任务仍失败的测试带入提交。

### Task 2 · P1 · writer 排队时目标被替换仍返回 Applied

**Files:** [`crates/api/src/strm_transition.rs:200`](../../../crates/api/src/strm_transition.rs#L200)、[`crates/api/src/strm_transition.rs:365`](../../../crates/api/src/strm_transition.rs#L365)、[`crates/api/src/strm_transition/staged_file.rs:20`](../../../crates/api/src/strm_transition/staged_file.rs#L20)、[`crates/api/src/strm_transition/staged_file.rs:94`](../../../crates/api/src/strm_transition/staged_file.rs#L94)、[`crates/store/src/library_write/strm_transition.rs:217`](../../../crates/store/src/library_write/strm_transition.rs#L217)、[`crates/store/src/schema/v1/library.sql:511`](../../../crates/store/src/schema/v1/library.sql#L511)。测试见 [`crates/api/tests/strm_transition.rs`](../../../crates/api/tests/strm_transition.rs)。

**Interfaces:** 复用 `StagedStrm` 身份与 observation，增加内部 `verify_staged_target(staged: &StagedStrm, path: &Path) -> Result<(), ReplaceWithStrmError>`。对外仍返回 `ReplaceWithStrmOutcome`。新增 `crates/store/src/library_write/strm_transition/intent.rs` 保存转换记录及条件状态更新。

**实测**　占用 Library writer，等待本次 STRM 已落盘且转换开始排队，将另一个合法 STRM 重命名到目标路径，在写入预算内释放 writer。实际返回 Applied，账本版本已推进，提交的内容版本与磁盘不同。原片此时仍在。原有回归只验证写入超时的回滚路径。

- [ ] 确认附录中的 `review_5ea_publish_race` 已加入上述测试模块。执行下列命令，预期命中 1 个测试，并在上文所述断言失败。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- review_5ea_publish_race --test-threads=4
```

- [ ] 先把现有回滚中对设备、inode、大小、时间和内容版本的判断提取为只读校验，供发布和回滚共用。加入原片版本与路径再检查，不得删除外部替换进来的目标。
- [ ] 在 Library 短事务中按 file_id、原 FileVersion、配置版本及唯一转换 ID 登记待确认的暂存目标。此时旧发布行仍对外可用，不得生成可执行的删除记录。事务返回后在锁外复核两份文件。这样附录测试中排队期间发生的替换会在推进账本前被识别。
- [ ] 最终事务按转换 ID、来源版本、库状态和配置版本条件更新。保留可恢复的原始行与关联变更，直到提交后再次复核磁盘成功。确认前不得让清理 worker 拿到删除任务、改订阅路径或发成功回执。若最终等待期间再次发生替换，按转换 ID 与已提交版本条件撤回本次变更，绝不能覆盖更新的扫描结果。
- [ ] 补齐恢复入口。启动时对未确认转换重新核实，校验失败则保留旧文件、记录冲突，只有本次创建且身份未变的暂存文件才可由 `rollback_if_owned` 清除。数据库与文件系统无法原子提交，保留任务 1 的删除前独立校验。
- [ ] 覆盖审查重点 3、4、5。分别在两个写入等待点替换目标，测试 delete_local 两种取值、取消、超时、重启及另一轮扫描抢先发布。断言冲突、原片和替入目标都保留、无错误订阅重写。以版本和文件内容为断言，避免依赖固定 sleep。
- [ ] 复跑本节测试，确认命中 1 项并通过。再跑下方对照，单独核查本任务的实现和测试差异。按任务暂存，避免把下一任务仍失败的测试带入提交。

## 验收

- [ ] 运行对照并核对实际测试名和数量，新增回归与原有行为都要通过。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 --test jellyfin -- strm_transition:: event_sources:: --test-threads=4
```

- [ ] 所有修复方案实施完毕后统一执行以下检查，全量套件只跑一次。通过后在当前分支分任务提交业务代码和测试，开发方案仅保留本地，不提交、不推送。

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
@@ -1025,3 +1025,166 @@
     .unwrap();
     assert!(matches!(dup, ReplaceWithStrmOutcome::Duplicate { .. }));
 }
+
+#[tokio::test]
+async fn review_5ea_damaged_strm() {
+    let fix = PresenceFixture::new();
+    let rel = "ReplacedTarget/Movie.mkv";
+    let (lib_id, file_id, mkv_path, _, size) = seed_local_movie(&fix, rel, false);
+    let store = fix.state.store();
+    let cov = store.file_coverage_by_id(file_id).unwrap().unwrap();
+    let user_id = UserId::new();
+    store
+        .insert_user(&domain::User {
+            id: user_id,
+            login: format!("rt-{user_id}"),
+            enabled: true,
+            role: domain::UserRole::Member,
+        })
+        .unwrap();
+    let session_id = store
+        .issue_play_session(
+            user_id,
+            "dev-1",
+            file_id,
+            cov.file.media_id,
+            domain::UnitKey::WHOLE,
+            &cov.file.version,
+            1000,
+        )
+        .unwrap();
+    let playing = store::playback::BoundPlaybackEvent {
+        user_id,
+        device_id: "dev-1".into(),
+        session_id,
+        generation: 1,
+        event_sequence: Some(1),
+        item: domain::TypedItemId::Work(cov.file.media_id),
+        source_id: domain::PhysicalSourceId {
+            file_id,
+            revision: cov.file.version.revision,
+        },
+        source_version: cov.file.version.source_version.clone(),
+        position_ms: Some(10_000),
+        duration_ms: Some(600_000),
+        audio_track: None,
+        subtitle_track: None,
+        paused: false,
+        playback_rate: 1.0,
+        rate_bps: 0,
+        client: Some("web".into()),
+        device_name: None,
+        client_version: None,
+        play_method: Some("DirectPlay".into()),
+        event_type: store::playback::PlaybackEventType::Playing,
+    };
+    assert_eq!(
+        store.commit_playback_event(&playing, 1_000_000).unwrap(),
+        store::playback::EventOutcome::Applied
+    );
+    let original_mkv = std::fs::read(&mkv_path).unwrap();
+    let out = replace_with_strm(
+        &fix.state,
+        current_req(&fix, lib_id, rel, STRM_URL.into(), true, Some(size)),
+    )
+    .await
+    .unwrap();
+    assert!(matches!(
+        out,
+        ReplaceWithStrmOutcome::Applied {
+            deferred_local_deletion: true,
+            ..
+        }
+    ));
+    let stopped = store::playback::BoundPlaybackEvent {
+        event_sequence: Some(2),
+        position_ms: Some(20_000),
+        paused: true,
+        event_type: store::playback::PlaybackEventType::Stopped,
+        ..playing
+    };
+    assert_eq!(
+        store.commit_playback_event(&stopped, 1_010_000).unwrap(),
+        store::playback::EventOutcome::Applied
+    );
+    let strm = mkv_path.with_extension("strm");
+    let old = std::fs::metadata(&strm).unwrap();
+    let file = std::fs::OpenOptions::new().write(true).open(&strm).unwrap();
+    std::io::Write::write_all(&mut &file, &vec![b'x'; old.len() as usize]).unwrap();
+    file.set_modified(old.modified().unwrap()).unwrap();
+    drop(file);
+    assert_eq!(
+        std::fs::metadata(&strm).unwrap().modified().unwrap(),
+        old.modified().unwrap()
+    );
+    assert!(marker::read_strm_url(&strm).is_none());
+    api::strm_transition::retry_queued_deletions_for_test(&fix.state).unwrap();
+    assert!(
+        mkv_path.exists(),
+        "unreadable STRM must not replace local movie"
+    );
+    assert_eq!(std::fs::read(&mkv_path).unwrap(), original_mkv);
+}
+
+#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
+async fn review_5ea_publish_race() {
+    use std::time::Duration;
+    let fix = PresenceFixture::new();
+    let rel = "Replaced/Replaced.mkv";
+    let (lib_id, _, path, _, size) = seed_local_movie(&fix, rel, false);
+    let dest = path.with_extension("strm");
+    let other = path.with_extension("incoming");
+    let other_bytes = b"https://example.invalid/different-source";
+    std::fs::write(&other, other_bytes).unwrap();
+    let store = fix.state.store();
+    let before = store
+        .resolve_strm_transition_target(lib_id, None, rel)
+        .unwrap();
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
+    let req_task = current_req(&fix, lib_id, rel, STRM_URL.into(), true, Some(size));
+    let state = fix.state.clone();
+    let task = tokio::spawn(async move { replace_with_strm(&state, req_task).await });
+    tokio::time::timeout(Duration::from_secs(3), async {
+        while !dest.is_file() || store.writer_waiters(store::Db::Library) == 0 {
+            tokio::time::sleep(Duration::from_millis(5)).await;
+        }
+    })
+    .await
+    .expect("waiting for Library writer after staging STRM");
+    assert_eq!(std::fs::read_to_string(&dest).unwrap().trim(), STRM_URL);
+    std::fs::rename(&other, &dest).unwrap();
+    release_tx.send(()).unwrap();
+    let out = task.await.unwrap();
+    worker.join().unwrap().unwrap();
+
+    let after = store
+        .resolve_strm_transition_target(lib_id, None, rel)
+        .unwrap();
+    assert_eq!(
+        (
+            out.is_err(),
+            after.file.version == before.file.version,
+            path.is_file()
+        ),
+        (true, true, true),
+        "outcome={out:?}, ledger={:?}, disk={:?}",
+        after.file.version,
+        library::current_source_version(&dest)
+    );
+    assert!(path.is_file());
+    assert_eq!(
+        std::fs::read(&dest).ok(),
+        Some(other_bytes.to_vec()),
+        "rollback deleted a different STRM"
+    );
+}
```

</details>
