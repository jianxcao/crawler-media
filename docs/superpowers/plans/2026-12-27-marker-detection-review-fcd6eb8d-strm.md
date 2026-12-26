# STRM 中断恢复、发布与订阅路径一致性 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 中断恢复时保住可用的播放入口，允许安全重投，并让订阅事实与最终发布的文件一致。

**Architecture:** 把文件准备、登记、发布、确认和跨库更新分为可恢复的步骤。先核实哪个文件仍可用，再决定是否撤回。独立持久化订阅更新义务。

**Tech Stack:** Rust 2024、Tokio、SQLite、Cargo 集成测试。

**Spec:** [`docs/plugins/process-plugins.md:501`](../../../docs/plugins/process-plugins.md#L501)、[`docs/adr/0005-jellyfin-compatible-playback.md`](../../../docs/adr/0005-jellyfin-compatible-playback.md)、[`docs/adr/0008-sqlite-system-of-record.md`](../../../docs/adr/0008-sqlite-system-of-record.md)。

## Global Constraints

- 审查范围 `origin/main@92eab65f...feat/marker-detection@fcd6eb8d`。以下均为待实施步骤。项目未上线，直接更新初始定义和调用方，不做数据迁移或兼容层。
- 通过对应读池读取，每库仅一个 writer，写事务内复核版本、所有权和准入。禁止嵌套 writer 或持锁跨异步等待、网络与文件 IO。跨库按可重放步骤处理。
- 插件不使用密钥。保留包和资产 SHA-256、管理员鉴权、按包授权、权限检查和宿主管理的 Site 凭据隔离。
- 媒体信息 worker 和远程读取并发默认各 1，可调 1–8，读取间隔默认 500 ms，可调 0–60000 ms。生产 Rust 文件最多 800 行，函数最多 120 行，测试文件最多 3000 行。
- 在支持本机子进程和回环监听的环境执行，普通测试最多同时两组。全部测试采用本地临时夹具。独立副本使用当前提交的 Cargo 产物和 `rustc --test` 编译对应测试模块。下文用仓库正式测试入口执行。

## Review Focus

1. 已提交的目标有效而原片缺失，必须保住唯一可用的 STRM。
2. 暂时无法读取文件时，不允许据此判断文件已失效。
3. 等待首次写入时调用方取消，目标路径不能被孤立文件占住。
4. 目标由其他进程替换后，回滚不能删除替换者的文件。
5. 跨库路径更新失败或进程退出，恢复后同一事实仅更新一次。

---

## 复现准备

- [ ] 在仓库根目录执行一次以下命令，加入附录中 3 项已复现的诊断。若已应用，跳过此步。每个任务先运行对应测试，确认失败在描述的行为断言。

```sh
plan="docs/superpowers/plans/2026-12-27-marker-detection-review-fcd6eb8d-strm.md"
extract_review_tests() {
    sed -n '/^```diff$/,/^```$/p' "$plan" | sed '1d;$d'
}
extract_review_tests | git apply --check --whitespace=error - &&
    extract_review_tests | git apply --whitespace=error -
```

### Task 1 · P1 · 原片已消失时，恢复流程删除唯一可用的播放入口

**Files:** [`crates/api/src/strm_transition.rs:500`](../../../crates/api/src/strm_transition.rs#L500)、[`crates/api/src/strm_transition.rs:583`](../../../crates/api/src/strm_transition.rs#L583)、[`crates/api/src/strm_transition/staged_file.rs:95`](../../../crates/api/src/strm_transition/staged_file.rs#L95)、[`crates/store/src/library_write/strm_transition/intent.rs:353`](../../../crates/store/src/library_write/strm_transition/intent.rs#L353)、[`crates/api/src/http/file_delete.rs:137`](../../../crates/api/src/http/file_delete.rs#L137)。测试见 [`crates/api/tests/strm_transition.rs`](../../../crates/api/tests/strm_transition.rs)。

**Interfaces:** 新增内部 `LocalSourceState::{Matches, Missing, Changed}`。让锁外来源检查返回 `Result<LocalSourceState, ReplaceWithStrmError>`，已提交阶段共用同一判定函数。保留提交前原片必须匹配的条件。

**实测**　通过 Store 公共入口构造 committed 状态，删除旧 MKV 并确认 STRM 可解析。执行恢复后账本回到不存在的 MKV，STRM 被删除，读取结果为 None。现实现把对旧文件的任何读取失败都视作撤回事由。

- [ ] 检查附录 `review_fcd_last_strm` 的前置条件，运行以下命令。预期命中 1 项并重现上述结果。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- review_fcd_last_strm --test-threads=4
```

- [ ] 将旧文件 NotFound、身份不匹配和暂时 IO 错误分开处理。目标可读且身份和来源版本相符、原片已缺失时，条件确认目标，跳过旧文件删除。只对这个经过验证的分支放宽原片存在条件。保留原有播放会话及更新版本保护。
- [ ] 目标有效且旧文件已变更时保留两者，禁止删除新原片，触发路径复核。目标失效时只允许在原片仍可用且版本一致的前提下撤回。若文件状态不确定，保留记录并在有界恢复任务中重试，不做物理删除。将前台第二次核验和启动恢复统一到该决策。
- [ ] 仅当撤回事务确实返回 `Ok(true)` 且重新检查目标仍属当前转换时，才执行 `rollback_if_owned`。核对审查重点 1、2、4，补充双缺失、暂时不可读、版本竞争、重复恢复和旧文件同名再创建的用例。禁止用网络请求验证播放地址。
- [ ] 复跑本节命令确认 1 项通过。核对下方相关对照，审查差异后按任务暂存实现及测试，避免包含其他未通过的用例。

### Task 2 · P2 · 首次写库前取消会留下孤立 STRM，阻塞同一请求

**Files:** [`crates/api/src/strm_transition/staged_file.rs:20`](../../../crates/api/src/strm_transition/staged_file.rs#L20)、[`crates/api/src/strm_transition/staged_file.rs:62`](../../../crates/api/src/strm_transition/staged_file.rs#L62)、[`crates/api/src/strm_transition.rs:230`](../../../crates/api/src/strm_transition.rs#L230)、[`crates/api/src/strm_transition.rs:440`](../../../crates/api/src/strm_transition.rs#L440)、[`crates/store/src/library_write/strm_transition/intent.rs:210`](../../../crates/store/src/library_write/strm_transition/intent.rs#L210)、[`crates/store/src/schema/v1/library.sql:522`](../../../crates/store/src/schema/v1/library.sql#L522)。测试见 [`crates/api/tests/strm_transition.rs`](../../../crates/api/tests/strm_transition.rs)。

**Interfaces:** 把 `publish_exclusive` 分成只生成同目录私有文件的准备步骤和 `publish_prepared(prepared: &PreparedStrm, dest: &Path) -> Result<(), ReplaceWithStrmError>`。`PreparedStrm` 保存临时路径、目标身份、内容观察值和转换 ID。

**实测**　占用 Library writer，转换进入排队后取消调用，等待写入等待者清零再释放。执行恢复仍有目标文件。原样重投返回 destination already exists。最终路径在首次登记之前已创建，恢复列表里没有这次操作。

- [ ] 检查附录 `review_fcd_cancelled_publish` 的前置条件，运行以下命令。预期命中 1 项并重现上述结果。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- review_fcd_cancelled_publish --test-threads=4
```

- [ ] 以转换 ID 生成私有临时文件，在锁外完成内容写入和同步，使用最终路径语义计算 STRM 内容版本。登记前不得创建最终文件名。准备步骤取消时只回收有所有权证据的临时文件。考虑阻塞任务可能继续执行，不依赖异步调用方析构完成登记或清理。
- [ ] 在 Library 短事务登记原片 FileVersion、根配置、临时路径、目标路径及身份。登记成功后锁外用排他硬链发布，目标存在时只接受已登记且身份一致的同次操作。绝不能覆盖同名无关文件。保留原先的内容和原片复核以及条件提交。
- [ ] 恢复时根据登记的身份处理只有临时文件、两个名字同时存在、只剩最终文件三种情况。清理完成后才移除意图。启动清理和前台取消共用规则。覆盖重点 3、4。调整旧的排队测试同步点，分别验证登记前无最终文件、发布后第二次排队期间替换目标得到冲突。
- [ ] 复跑本节命令确认 1 项通过。核对下方相关对照，审查差异后按任务暂存实现及测试，避免包含其他未通过的用例。

### Task 3 · P2 · 恢复确认成功后订阅事实仍指向已删除的原片

**Files:** [`crates/api/src/strm_transition.rs:249`](../../../crates/api/src/strm_transition.rs#L249)、[`crates/api/src/strm_transition.rs:294`](../../../crates/api/src/strm_transition.rs#L294)、[`crates/api/src/strm_transition.rs:590`](../../../crates/api/src/strm_transition.rs#L590)、[`crates/api/src/strm_transition.rs:615`](../../../crates/api/src/strm_transition.rs#L615)、[`crates/store/src/library_write/strm_transition/intent.rs:399`](../../../crates/store/src/library_write/strm_transition/intent.rs#L399)、[`crates/store/src/ledger.rs:205`](../../../crates/store/src/ledger.rs#L205)、[`crates/api/src/job_loop.rs:300`](../../../crates/api/src/job_loop.rs#L300)。测试见 [`crates/api/tests/strm_transition.rs`](../../../crates/api/tests/strm_transition.rs)。

**Interfaces:** 复用 `Store::rewrite_fact_paths` 的旧路径条件写入，新增 Library 侧待办记录，键为 transition_id，保存 media_id、file_id、已确认的 FileVersion、旧路径与新路径。执行入口统一为 `drain_strm_fact_rewrites(state: &ApiState) -> Result<usize, store::StoreError>`。

**实测**　预置指向旧 MKV 的订阅事实后执行 committed 恢复。账本已指向 STRM，清理后 MKV 不存在，subscribe_facts.path 仍然指向 MKV。正常请求在确认后单独执行一次更新，恢复与 Duplicate 分支都无法补写。

- [ ] 检查附录 `review_fcd_recovered_subscription` 的前置条件，运行以下命令。预期命中 1 项并重现上述结果。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- review_fcd_recovered_subscription --test-threads=4
```

- [ ] 确认事务中在删除转换记录前写入订阅更新待办，前台、恢复与重复请求共用处理入口。在 Library 读池核对目标仍为相同文件和版本，再独立执行 Subscribe 条件更新，同时维护 path_key。已被其他发布更新的事实不得覆盖。
- [ ] Subscribe 成功后用单独的 Library 事务按转换 ID 结清。写忙时保留待办，后续由启动和周期任务有界重试。确保原片删除与订阅复核之间不会因短暂旧路径缺失而误清事实，优先在路径更新完成后释放删除任务。
- [ ] 覆盖重点 5。分别注入确认后退出、Subscribe 写失败、Subscribe 成功但结清前退出、Duplicate 重放和旧路径已分配给新发布，检查最终 path 与 path_key 一致、原始评分不变且不产生重复事实。
- [ ] 复跑本节命令确认 1 项通过。核对下方相关对照，审查差异后按任务暂存实现及测试，避免包含其他未通过的用例。

## 验收

- [ ] 本方案全部任务完成后运行以下对照。新旧用例都应通过，核对过滤条件命中实际测试。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 --test jellyfin -- strm_transition:: event_sources:: --test-threads=4
```

- [ ] 全部方案实施后统一执行下列检查，完整 workspace 套件只跑一次。验证通过后在当前分支按任务提交实现与测试，方案仅本地保留，不提交、不推送。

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
@@ -1533,3 +1533,189 @@
     assert_eq!(std::fs::read(&strm2).unwrap(), replacement);
     assert!(mkv2.exists());
 }
+
+fn committed_for_review(
+    fix2: &PresenceFixture,
+) -> (LedgerId, std::path::PathBuf, std::path::PathBuf) {
+    let rel2 = "RecoverStaged/Movie.mkv";
+    let (lib2, fid2, mkv2, _, sz2) = seed_local_movie(&fix2, rel2, false);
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
+    s2.commit_pending_strm_transition("tx-staged-ctrl").unwrap();
+    (fid2, mkv2, strm2)
+}
+#[test]
+fn review_fcd_last_strm() {
+    let fix = PresenceFixture::new();
+    let (fid, local, target) = committed_for_review(&fix);
+    std::fs::remove_file(&local).unwrap();
+    assert_eq!(marker::read_strm_url(&target).as_deref(), Some(STRM_URL));
+    api::strm_transition::recover_pending_strm_transitions(&fix.state).unwrap();
+    let row = fix.state.store().file_coverage_by_id(fid).unwrap().unwrap();
+    assert_eq!(
+        (
+            row.file.path == target,
+            marker::read_strm_url(&target).as_deref()
+        ),
+        (true, Some(STRM_URL)),
+        "ledger={:?}, exists={}",
+        row.file.path,
+        row.file.path.exists()
+    );
+}
+#[test]
+fn review_fcd_recovered_subscription() {
+    let fix = PresenceFixture::new();
+    let (file_id, mkv_path, target) = committed_for_review(&fix);
+    let store = fix.state.store();
+    let cov = store.file_coverage_by_id(file_id).unwrap().unwrap();
+    let user_id = UserId::new();
+    store
+        .insert_user(&domain::User {
+            id: user_id,
+            login: format!("sub-{user_id}"),
+            enabled: true,
+            role: domain::UserRole::Member,
+        })
+        .unwrap();
+
+    let sub_db = Connection::open(store.data_dir().join("subscribe.db")).unwrap();
+    sub_db
+        .execute(
+            "INSERT INTO subscribes(id, user_id, media_id, coverage_kind, fetch_mode, filter_id, created_at, updated_at, jobs_sync_generation, lifecycle_epoch)
+             VALUES ('sub-1', ?1, ?2, 'work', 'auto', 'default', 100, 100, 'gen-1', 1)",
+            params![user_id.to_string(), cov.file.media_id.to_string()],
+        )
+        .unwrap();
+    let mkv_str = mkv_path.to_string_lossy().into_owned();
+    let mkv_key = store.recorded_path_key(&mkv_str);
+    sub_db
+        .execute(
+            "INSERT INTO subscribe_facts(subscribe_id, season, episode, score, path, path_key)
+             VALUES ('sub-1', -1, -1, 90, ?1, ?2)",
+            params![mkv_str, mkv_key],
+        )
+        .unwrap();
+    drop(sub_db);
+
+    api::strm_transition::recover_pending_strm_transitions(&fix.state).unwrap();
+    assert_eq!(
+        store
+            .file_coverage_by_id(file_id)
+            .unwrap()
+            .unwrap()
+            .file
+            .path,
+        target
+    );
+    api::strm_transition::retry_queued_deletions_for_test(&fix.state).unwrap();
+    assert!(!mkv_path.exists());
+    let expected_strm = mkv_path
+        .with_extension("strm")
+        .to_string_lossy()
+        .into_owned();
+    let sub_db = Connection::open(store.data_dir().join("subscribe.db")).unwrap();
+    let fact_path: String = sub_db
+        .query_row(
+            "SELECT path FROM subscribe_facts WHERE subscribe_id = 'sub-1'",
+            [],
+            |r| r.get(0),
+        )
+        .unwrap();
+    assert_eq!(fact_path, expected_strm);
+    drop(sub_db);
+}
+#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
+async fn review_fcd_cancelled_publish() {
+    use std::time::Duration;
+    // 1. delete_local=false race while waiting for Library writer still conflicts and keeps replaced STRM.
+    let fix = PresenceFixture::new();
+    let rel = "NoDeleteRace/Movie.mkv";
+    let (lib_id, _, path, _, size) = seed_local_movie(&fix, rel, false);
+    let dest = path.with_extension("strm");
+    let store = fix.state.store();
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
+    let req_task = current_req(&fix, lib_id, rel, STRM_URL.into(), false, Some(size));
+    let state = fix.state.clone();
+    let task = tokio::spawn(async move { replace_with_strm(&state, req_task).await });
+    tokio::time::timeout(Duration::from_secs(3), async {
+        while store.writer_waiters(store::Db::Library) == 0 {
+            tokio::time::sleep(Duration::from_millis(5)).await;
+        }
+    })
+    .await
+    .expect("waiting for Library writer");
+    task.abort();
+    assert!(task.await.unwrap_err().is_cancelled());
+    tokio::time::timeout(Duration::from_secs(3), async {
+        while store.writer_waiters(store::Db::Library) > 0 {
+            tokio::time::sleep(Duration::from_millis(5)).await;
+        }
+    })
+    .await
+    .unwrap();
+    release_tx.send(()).unwrap();
+    worker.join().unwrap().unwrap();
+    api::strm_transition::recover_pending_strm_transitions(&fix.state).unwrap();
+    let orphan = dest.is_file();
+    let retry = current_req(&fix, lib_id, rel, STRM_URL.into(), false, Some(size));
+    let result = replace_with_strm(&fix.state, retry).await;
+    assert!(result.is_ok(), "orphan={orphan}, replay={result:?}");
+}
```

</details>
